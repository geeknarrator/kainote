//! Native reMarkable 1 Linux hardware backend:
//! - Direct `/dev/fb0` mmap (fast u16 LUT RGB565 blit) + NXP i.MX6 `MXCFB_SEND_UPDATE` ioctls
//! - Exact 16-byte Linux ARMv7 `input_event` reader (immune to musl 1.2 64-bit `time_t` mismatch!)
//! - Auto-discovered `/dev/input/event*` for Wacom EMR stylus, `cyttsp5_mt` touchscreen, and 3 GPIO buttons
//! - Battery status from `/sys/class/power_supply/bq27441-0/capacity`

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;

use anyhow::{bail, Context, Result};
use kainote_protocol::{Rect, DISPLAY_HEIGHT, DISPLAY_WIDTH};

use crate::{Canvas, InputEvent, PhysicalButton, PlatformBackend, RefreshMode};

// Linux fbdev ioctls
const FBIOGET_VSCREENINFO: libc::Ioctl = 0x4600 as libc::Ioctl;
const FBIOGET_FSCREENINFO: libc::Ioctl = 0x4602 as libc::Ioctl;

// NXP i.MX6 EPDC MXCFB_SEND_UPDATE & MXCFB_WAIT_FOR_UPDATE_COMPLETE ioctls
const MXCFB_SEND_UPDATE_V2: libc::Ioctl = 0x4048_462e_u32 as libc::Ioctl;
const MXCFB_SEND_UPDATE_V1: libc::Ioctl = 0x4040_462e_u32 as libc::Ioctl;
const MXCFB_WAIT_COMPLETE_V2: libc::Ioctl = 0xc008_462f_u32 as libc::Ioctl;
const MXCFB_WAIT_COMPLETE_V1: libc::Ioctl = 0x4004_462f_u32 as libc::Ioctl;

const WAVEFORM_MODE_INIT: u32 = 0x0;
const WAVEFORM_MODE_DU: u32 = 0x1;
const WAVEFORM_MODE_GC16: u32 = 0x2;
/// `xochitl`'s exact `FastGrayscale` / `Content` mode (`3` in `libqsgepaper.so`):
/// full 16-level grayscale without black-invert flashing!
const WAVEFORM_MODE_GC16_FAST: u32 = 0x3;

const UPDATE_MODE_PARTIAL: u32 = 0x0;
const UPDATE_MODE_FULL: u32 = 0x1;
/// Verified from `libqsgepaper.so` (`EPFramebufferTcon::sendTConUpdate` @ `0x257c8`):
/// `TEMP_USE_AMBIENT` on reMarkable 1 is `0x1000` (4096) — NOT `0x1001` (which `mxc_epdc_fb`
/// treated as 4097°C -> 50°C hot-panel short pulses, causing severe room-temp ghosting/ink blurs!).
const TEMP_USE_AMBIENT: i32 = 0x1000;
/// Verified from `libqsgepaper.so` (`0x257cc`): `DU` (mode 1) uses fixed `24` (24°C) for crisp pen/mono.
const TEMP_USE_REMARKABLE_DRAW: i32 = 24;
const EPDC_FLAG_FORCE_MONOCHROME: u32 = 0x01;

// Linux evdev constants
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;

const BTN_TOOL_PEN: u16 = 0x140;
const BTN_TOOL_RUBBER: u16 = 0x141;
const BTN_TOUCH: u16 = 0x14a;
const KEY_HOME: u16 = 102;
const KEY_LEFT: u16 = 105;
const KEY_RIGHT: u16 = 106;
const KEY_POWER: u16 = 116;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_PRESSURE: u16 = 0x18;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_TOUCH_MAJOR: u16 = 0x30;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const MAX_MT_SLOTS: usize = 5;
/// Lock out all capacitive touch for 1.1s while and after the Wacom stylus is in hover/touch proximity!
const PALM_REJECT_COOLDOWN_MS: u128 = 1100;

/// Exact 32-bit ARMv7 Linux kernel `struct input_event` layout (16 bytes).
/// Crucial: musl 1.2+ on ARMv7 uses 64-bit `time_t` (making `libc::input_event` 24 bytes),
/// while Linux 5.4 ARMv7 `/dev/input/event*` ALWAYS emits 16-byte structs!
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct KernelInputEvent {
    #[cfg(target_pointer_width = "32")]
    tv_sec: u32,
    #[cfg(target_pointer_width = "32")]
    tv_usec: u32,
    #[cfg(target_pointer_width = "64")]
    tv_sec: u64,
    #[cfg(target_pointer_width = "64")]
    tv_usec: u64,
    type_: u16,
    code: u16,
    value: i32,
}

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

#[repr(C)]
#[derive(Default)]
struct InputAbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

fn eviocgabs(axis: u16) -> libc::Ioctl {
    ((2u32 << 30) | (24u32 << 16) | ((b'E' as u32) << 8) | (0x40 + axis as u32)) as libc::Ioctl
}

fn eviocgkey(len: usize) -> libc::Ioctl {
    ((2u32 << 30) | ((len as u32) << 16) | ((b'E' as u32) << 8) | 0x18) as libc::Ioctl
}

#[inline]
fn test_key_bit(bits: &[u8], code: u16) -> bool {
    let idx = (code as usize) / 8;
    idx < bits.len() && (bits[idx] & (1u8 << (code & 7))) != 0
}

/// Precomputed grayscale -> RGB565 LUT for ultra-fast framebuffer blits on ARMv7.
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

struct WacomState {
    file: File,
    max_x: f32,
    max_y: f32,
    max_pressure: f32,
    raw_x: i32,
    raw_y: i32,
    raw_pressure: i32,
    pen_prox: bool,
    touching: bool,
    was_touching: bool,
    rubber_active: bool,
    last_active: Option<std::time::Instant>,
}

#[derive(Clone, Copy, Default)]
struct TouchSlot {
    active: bool,
    initialized: bool,
    raw_x: i32,
    raw_y: i32,
    touch_major: i32,
    smooth_x: f32,
    smooth_y: f32,
}

struct TouchState {
    file: File,
    max_x: f32,
    max_y: f32,
    max_major: f32,
    cur_slot: usize,
    slot_valid: bool,
    slots: [TouchSlot; MAX_MT_SLOTS],
    session_active: bool,
    suppressed_by_palm: bool,
    pinch_committed: bool,
    gesture_moved: bool,
    had_multi: bool,
    single_start: Option<(f32, f32)>,
    single_last: Option<(f32, f32)>,
    init_pinch_dist: Option<f32>,
    prev_pinch_dist: Option<f32>,
}

impl TouchState {
    #[inline]
    fn update_slot_smooth(max_x: f32, max_y: f32, s: &mut TouchSlot) -> (f32, f32) {
        // rM1 cyttsp5_mt portrait mapping (inverted on both axes) + EMA low-pass filter
        // to eliminate raw 767x1023 capacitive sensor quantization jitter.
        let rx = (((max_x - s.raw_x as f32) / max_x) * DISPLAY_WIDTH as f32)
            .clamp(0.0, (DISPLAY_WIDTH - 1) as f32);
        let ry = (((max_y - s.raw_y as f32) / max_y) * DISPLAY_HEIGHT as f32)
            .clamp(0.0, (DISPLAY_HEIGHT - 1) as f32);
        if !s.initialized {
            s.smooth_x = rx;
            s.smooth_y = ry;
            s.initialized = true;
        } else {
            s.smooth_x = 0.80 * rx + 0.20 * s.smooth_x;
            s.smooth_y = 0.80 * ry + 0.20 * s.smooth_y;
        }
        (s.smooth_x, s.smooth_y)
    }
}

pub struct Rm1Backend {
    fb_file: File,
    fb_ptr: *mut u8,
    fb_len: usize,
    line_length: usize,
    bpp: u32,
    marker: u32,
    /// Tracks the most recently submitted EPDC marker (any size) so `suspend()` waits for full settle.
    last_sent_marker: Option<u32>,
    /// Tracks the most recent large-region EPDC marker so we never overwrite `/dev/fb0` mid-DMA!
    last_large_marker: Option<u32>,
    /// True if any pixels were driven with `EPDC_FLAG_FORCE_MONOCHROME` since the last full grayscale pass.
    monochrome_tainted: bool,
    use_v1_ioctl: bool,
    /// Cached grayscale shadow of what is currently in `/dev/fb0` (enables fast row-diff skipping).
    shadow_gray: Vec<u8>,
    shadow_valid: bool,
    /// L1-cached RGB565 row staging buffer for burst `memcpy` writes to uncached `/dev/fb0`.
    row_buf: Vec<u16>,
    /// Counts `GC16_FAST` full-ish refreshes since the last `GC16` clean-up.
    gl16_since_gc16: u8,
    /// Reusable evdev buffer to avoid per-tick heap allocations in `poll_events()`.
    ev_buf: Vec<KernelInputEvent>,
    wacom: Option<WacomState>,
    touch: Option<TouchState>,
    buttons: Option<File>,
}

impl Drop for Rm1Backend {
    fn drop(&mut self) {
        if !self.fb_ptr.is_null() {
            unsafe {
                libc::munmap(self.fb_ptr as *mut libc::c_void, self.fb_len);
            }
        }
    }
}

impl Rm1Backend {
    pub fn open() -> Result<Self> {
        let fb_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/fb0")
            .context("failed to open /dev/fb0 (are you running on reMarkable 1 as root?)")?;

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

        eprintln!(
            "[rm1] fb0: {}x{} bpp={} stride={} rotate={} input_event_size={}",
            var.xres,
            var.yres,
            var.bits_per_pixel,
            fix.line_length,
            var.rotate,
            std::mem::size_of::<KernelInputEvent>()
        );

        let (wacom, touch, buttons) = discover_input_devices();

        Ok(Self {
            fb_file,
            fb_ptr: ptr as *mut u8,
            fb_len,
            line_length: fix.line_length as usize,
            bpp: var.bits_per_pixel,
            marker: 1,
            last_sent_marker: None,
            last_large_marker: None,
            monochrome_tainted: false,
            use_v1_ioctl: false,
            shadow_gray: vec![255u8; (DISPLAY_WIDTH * DISPLAY_HEIGHT) as usize],
            shadow_valid: false,
            row_buf: vec![0u16; DISPLAY_WIDTH as usize],
            gl16_since_gc16: 0,
            ev_buf: Vec::with_capacity(64),
            wacom,
            touch,
            buttons,
        })
    }

    /// Waits until a previously submitted large EPDC update finishes reading `/dev/fb0`
    /// and driving its LUT so subsequent frames NEVER tear `/dev/fb0` or pile up collisions!
    fn wait_for_marker(&self, marker: u32) {
        if marker == 0 {
            return;
        }
        let fd = self.fb_file.as_raw_fd();
        if !self.use_v1_ioctl {
            let mut mdata = MxcfbUpdateMarkerData {
                update_marker: marker,
                collision_test: 0,
            };
            unsafe {
                let _ = libc::ioctl(fd, MXCFB_WAIT_COMPLETE_V2, &mut mdata);
            }
        } else {
            let mut m = marker;
            unsafe {
                let _ = libc::ioctl(fd, MXCFB_WAIT_COMPLETE_V1, &mut m);
            }
        }
    }

    fn send_epdc_update(&mut self, region: Rect, mode: RefreshMode) -> Result<()> {
        // Align update rect to 4px boundaries for optimal i.MX6 EPDC DMA alignment.
        let x1 = region.x & !3;
        let y1 = region.y & !3;
        let x2 = (region.right().saturating_add(3) & !3).min(DISPLAY_WIDTH);
        let y2 = (region.bottom().saturating_add(3) & !3).min(DISPLAY_HEIGHT);
        let rect = MxcfbRect {
            top: y1,
            left: x1,
            width: x2.saturating_sub(x1).max(4),
            height: y2.saturating_sub(y1).max(4),
        };
        let is_large = rect.width * rect.height > (DISPLAY_WIDTH * DISPLAY_HEIGHT) / 4;

        let (waveform, update_mode, temp, flags) = match mode {
            // Exact `xochitl` DU mode (`waveform = 1, temp = 24` + monochrome) for silky ~120ms pen strokes!
            RefreshMode::FastInk => {
                self.monochrome_tainted = true;
                (
                    WAVEFORM_MODE_DU,
                    UPDATE_MODE_PARTIAL,
                    TEMP_USE_REMARKABLE_DRAW,
                    EPDC_FLAG_FORCE_MONOCHROME,
                )
            }
            // Exact `xochitl` FastGrayscale mode (`waveform = 3, temp = 0x1000`):
            // drives all 16 gray levels cleanly at room temperature with zero black flash!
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
            // GC16 partial (~420ms) guarantees zero ghosting/bleed-through when opening/closing overlays.
            RefreshMode::Crisp => {
                self.gl16_since_gc16 = 0;
                (WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL, TEMP_USE_AMBIENT, 0)
            }
            // GC16 FULL (`update_mode = 1, temp = 0x1000` — `xochitl`'s `BlinkNow`) wipes 100% of glass!
            RefreshMode::FullClear => {
                self.gl16_since_gc16 = 0;
                (WAVEFORM_MODE_GC16, UPDATE_MODE_FULL, TEMP_USE_AMBIENT, 0)
            }
        };
        self.marker = self.marker.wrapping_add(1).max(1);
        self.last_sent_marker = Some(self.marker);
        if is_large {
            self.last_large_marker = Some(self.marker);
        }

        let fd = self.fb_file.as_raw_fd();
        if !self.use_v1_ioctl {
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
            eprintln!("[rm1] MXCFB_SEND_UPDATE_V2 failed (rc={rc}), switching to V1");
            self.use_v1_ioctl = true;
        }

        let data_v1 = MxcfbUpdateDataV1 {
            update_region: rect,
            waveform_mode: if mode == RefreshMode::FullClear {
                WAVEFORM_MODE_INIT
            } else if mode == RefreshMode::FastInk {
                WAVEFORM_MODE_DU
            } else {
                waveform
            },
            update_mode,
            update_marker: self.marker,
            temp,
            flags,
            alt_buffer_data: MxcfbAltBufferData::default(),
        };
        let rc = unsafe { libc::ioctl(fd, MXCFB_SEND_UPDATE_V1, &data_v1) };
        if rc < 0 {
            bail!("MXCFB_SEND_UPDATE ioctl failed");
        }
        Ok(())
    }
}

impl PlatformBackend for Rm1Backend {
    fn present(&mut self, canvas: &Canvas, region: Rect, mode: RefreshMode) -> Result<()> {
        let r = canvas.clamp_rect(region);
        if r.is_empty() {
            return Ok(());
        }

        let is_large = r.w * r.h > (DISPLAY_WIDTH * DISPLAY_HEIGHT) / 4;
        // CRITICAL: Never overwrite `/dev/fb0` while a previous large EPDC update is still scanning it!
        // Small non-overlapping HUD badges (`!is_large`) never wait so input stays 100% responsive.
        if is_large && self.last_large_marker.is_some() {
            if let Some(prev_marker) = self.last_large_marker.take() {
                self.wait_for_marker(prev_marker);
            }
        }

        let cw = canvas.width as usize;
        let taint_flush = mode != RefreshMode::FastInk && self.monochrome_tainted;
        if taint_flush {
            self.monochrome_tainted = false;
        }
        let force_all = matches!(
            mode,
            RefreshMode::FullClear | RefreshMode::Crisp | RefreshMode::Regal
        ) || taint_flush
            || !self.shadow_valid;
        let can_diff = !force_all && self.shadow_gray.len() == canvas.pixels.len();

        let mut changed_min_y = u32::MAX;
        let mut changed_max_y = 0u32;

        if self.bpp == 16 {
            let fb_u16_len = self.fb_len / 2;
            let stride_u16 = self.line_length / 2;
            let x0 = r.x as usize;
            let x1 = r.right() as usize;
            let span = x1 - x0;
            if self.row_buf.len() < span {
                self.row_buf.resize(span, 0);
            }

            for y in r.y as usize..r.bottom() as usize {
                let row_off = y * cw;
                let src_row = &canvas.pixels[row_off + x0..row_off + x1];
                let shadow_row = &mut self.shadow_gray[row_off + x0..row_off + x1];

                if can_diff && src_row == shadow_row {
                    continue;
                }
                shadow_row.copy_from_slice(src_row);
                changed_min_y = changed_min_y.min(y as u32);
                changed_max_y = changed_max_y.max(y as u32);

                let dst_start = y * stride_u16 + x0;
                if dst_start + span <= fb_u16_len {
                    // Convert into L1-cached staging row (4px unrolled LUT), then burst-copy to uncached /dev/fb0!
                    let staged = &mut self.row_buf[..span];
                    let mut i = 0;
                    let end4 = span & !3;
                    while i < end4 {
                        staged[i] = RGB565_LUT[src_row[i] as usize];
                        staged[i + 1] = RGB565_LUT[src_row[i + 1] as usize];
                        staged[i + 2] = RGB565_LUT[src_row[i + 2] as usize];
                        staged[i + 3] = RGB565_LUT[src_row[i + 3] as usize];
                        i += 4;
                    }
                    while i < span {
                        staged[i] = RGB565_LUT[src_row[i] as usize];
                        i += 1;
                    }
                    unsafe {
                        let dst_ptr = (self.fb_ptr as *mut u16).add(dst_start);
                        std::ptr::copy_nonoverlapping(staged.as_ptr(), dst_ptr, span);
                    }
                }
            }
        } else if self.bpp == 8 {
            let fb_slice = unsafe { std::slice::from_raw_parts_mut(self.fb_ptr, self.fb_len) };
            for y in r.y..r.bottom() {
                let src_start = y as usize * cw + r.x as usize;
                let len = r.w as usize;
                let src_row = &canvas.pixels[src_start..src_start + len];
                let shadow_row = &mut self.shadow_gray[src_start..src_start + len];
                if can_diff && src_row == shadow_row {
                    continue;
                }
                shadow_row.copy_from_slice(src_row);
                changed_min_y = changed_min_y.min(y);
                changed_max_y = changed_max_y.max(y);

                let dst_start = y as usize * self.line_length + r.x as usize;
                if dst_start + len <= fb_slice.len() {
                    fb_slice[dst_start..dst_start + len].copy_from_slice(src_row);
                }
            }
        }

        if force_all && r == canvas.full_rect() {
            self.shadow_valid = true;
        }

        if !force_all && changed_min_y > changed_max_y {
            // Nothing actually changed on screen; skip EPDC ioctl completely!
            return Ok(());
        }

        let epdc_rect = if force_all {
            r
        } else {
            Rect::new(r.x, changed_min_y, r.w, changed_max_y - changed_min_y + 1)
        };
        self.send_epdc_update(epdc_rect, mode)
    }

    fn wait_for_events(&mut self, timeout_ms: i32) {
        let mut fds = [libc::pollfd {
            fd: -1,
            events: libc::POLLIN,
            revents: 0,
        }; 3];
        let mut count = 0usize;
        if let Some(w) = &self.wacom {
            fds[count].fd = w.file.as_raw_fd();
            count += 1;
        }
        if let Some(t) = &self.touch {
            fds[count].fd = t.file.as_raw_fd();
            count += 1;
        }
        if let Some(b) = &self.buttons {
            fds[count].fd = b.as_raw_fd();
            count += 1;
        }
        if count > 0 {
            unsafe {
                libc::poll(fds.as_mut_ptr(), count as libc::nfds_t, timeout_ms);
            }
        } else if timeout_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(timeout_ms as u64));
        }
    }

    fn poll_events(&mut self, out: &mut Vec<InputEvent>) -> Result<()> {
        // 1. Wacom EMR stylus (reuses self.ev_buf -> zero heap allocations!)
        if let Some(w) = &mut self.wacom {
            self.ev_buf.clear();
            read_input_events(&mut w.file, &mut self.ev_buf);
            for &ev in &self.ev_buf {
                match (ev.type_, ev.code) {
                    (EV_ABS, ABS_X) => w.raw_x = ev.value,
                    (EV_ABS, ABS_Y) => w.raw_y = ev.value,
                    (EV_ABS, ABS_PRESSURE) => w.raw_pressure = ev.value,
                    (EV_KEY, BTN_TOOL_PEN) => {
                        w.pen_prox = ev.value != 0;
                        if !w.pen_prox && !w.rubber_active {
                            w.touching = false;
                            w.raw_pressure = 0;
                        }
                        w.last_active = Some(std::time::Instant::now());
                    }
                    (EV_KEY, BTN_TOUCH) => {
                        w.touching = ev.value != 0;
                        w.last_active = Some(std::time::Instant::now());
                    }
                    (EV_KEY, BTN_TOOL_RUBBER) => {
                        w.rubber_active = ev.value != 0;
                        if !w.pen_prox && !w.rubber_active {
                            w.touching = false;
                            w.raw_pressure = 0;
                        }
                        w.last_active = Some(std::time::Instant::now());
                    }
                    (EV_SYN, SYN_DROPPED) => {
                        // Resync Wacom key & axis state directly from the kernel on evdev buffer overrun
                        // so `touching` / `pen_prox` can NEVER get stuck true and lock out touch!
                        let mut key_bits = [0u8; 96];
                        if unsafe {
                            libc::ioctl(
                                w.file.as_raw_fd(),
                                eviocgkey(key_bits.len()),
                                key_bits.as_mut_ptr(),
                            )
                        } >= 0
                        {
                            w.pen_prox = test_key_bit(&key_bits, BTN_TOOL_PEN);
                            w.rubber_active = test_key_bit(&key_bits, BTN_TOOL_RUBBER);
                            w.touching = (w.pen_prox || w.rubber_active)
                                && test_key_bit(&key_bits, BTN_TOUCH);
                        }
                        let mut info = InputAbsInfo::default();
                        if unsafe { libc::ioctl(w.file.as_raw_fd(), eviocgabs(ABS_X), &mut info) }
                            >= 0
                        {
                            w.raw_x = info.value;
                        }
                        if unsafe { libc::ioctl(w.file.as_raw_fd(), eviocgabs(ABS_Y), &mut info) }
                            >= 0
                        {
                            w.raw_y = info.value;
                        }
                        if unsafe {
                            libc::ioctl(w.file.as_raw_fd(), eviocgabs(ABS_PRESSURE), &mut info)
                        } >= 0
                        {
                            w.raw_pressure = info.value;
                        }
                        if !w.touching && w.was_touching {
                            out.push(InputEvent::PenUp);
                            w.was_touching = false;
                        }
                    }
                    (EV_SYN, SYN_REPORT) => {
                        if w.pen_prox || w.rubber_active || w.touching || w.was_touching {
                            w.last_active = Some(std::time::Instant::now());
                        }
                        let dx = (w.raw_y as f32 / w.max_y) * DISPLAY_WIDTH as f32;
                        let dy = ((w.max_x - w.raw_x as f32) / w.max_x) * DISPLAY_HEIGHT as f32;
                        let x = dx.clamp(0.0, (DISPLAY_WIDTH - 1) as f32);
                        let y = dy.clamp(0.0, (DISPLAY_HEIGHT - 1) as f32);
                        let pressure = (w.raw_pressure as f32 / w.max_pressure).clamp(0.0, 1.0);

                        if w.touching && !w.was_touching {
                            if w.rubber_active {
                                out.push(InputEvent::AltEraserDown { x, y });
                            } else {
                                out.push(InputEvent::PenDown { x, y, pressure });
                            }
                        } else if w.touching && w.was_touching {
                            if w.rubber_active {
                                out.push(InputEvent::AltEraserMove { x, y });
                            } else {
                                out.push(InputEvent::PenMove { x, y, pressure });
                            }
                        } else if !w.touching && w.was_touching {
                            if w.rubber_active {
                                out.push(InputEvent::AltEraserUp);
                            } else {
                                out.push(InputEvent::PenUp);
                            }
                        }
                        w.was_touching = w.touching;
                    }
                    _ => {}
                }
            }
        }

        let palm_locked = self.wacom.as_ref().is_some_and(|w| {
            w.pen_prox
                || w.rubber_active
                || w.touching
                || w.last_active
                    .is_some_and(|ts| ts.elapsed().as_millis() < PALM_REJECT_COOLDOWN_MS)
        });

        // 2. Capacitive touchscreen (cyttsp5_mt — strict palm rejection: ONLY button taps & 2-finger pinch-zoom!)
        if let Some(t) = &mut self.touch {
            if palm_locked {
                t.suppressed_by_palm = true;
            }
            self.ev_buf.clear();
            read_input_events(&mut t.file, &mut self.ev_buf);
            for &ev in &self.ev_buf {
                match (ev.type_, ev.code) {
                    (EV_ABS, ABS_MT_SLOT) => {
                        if ev.value >= 0 && (ev.value as usize) < MAX_MT_SLOTS {
                            t.cur_slot = ev.value as usize;
                            t.slot_valid = true;
                        } else {
                            t.slot_valid = false;
                        }
                    }
                    (EV_ABS, ABS_MT_TRACKING_ID) if t.slot_valid => {
                        let now_active = ev.value >= 0;
                        t.slots[t.cur_slot].active = now_active;
                        if !now_active {
                            t.slots[t.cur_slot].initialized = false;
                            t.slots[t.cur_slot].touch_major = 0;
                        }
                    }
                    (EV_ABS, ABS_MT_TOUCH_MAJOR) if t.slot_valid => {
                        t.slots[t.cur_slot].touch_major = ev.value;
                    }
                    (EV_ABS, ABS_MT_POSITION_X) if t.slot_valid => {
                        t.slots[t.cur_slot].raw_x = ev.value;
                    }
                    (EV_ABS, ABS_MT_POSITION_Y) if t.slot_valid => {
                        t.slots[t.cur_slot].raw_y = ev.value;
                    }
                    (EV_SYN, SYN_DROPPED) => {
                        // Reset touch slot tracking on evdev overrun so no ghost finger slot remains active.
                        t.slots = [TouchSlot::default(); MAX_MT_SLOTS];
                        t.session_active = false;
                        t.suppressed_by_palm = false;
                        t.pinch_committed = false;
                        t.gesture_moved = false;
                        t.had_multi = false;
                        t.single_start = None;
                        t.single_last = None;
                        t.init_pinch_dist = None;
                        t.prev_pinch_dist = None;
                    }
                    (EV_SYN, SYN_REPORT) => {
                        let mut active_pts = [(0.0f32, 0.0f32); 2];
                        let mut active_count = 0usize;
                        let mut palm_blob = false;
                        let max_x = t.max_x;
                        let max_y = t.max_y;
                        let palm_major_thresh = if t.max_major >= 20.0 {
                            (t.max_major * 0.36) as i32
                        } else {
                            i32::MAX
                        };
                        for s in &mut t.slots {
                            if s.active {
                                if s.touch_major >= palm_major_thresh {
                                    palm_blob = true;
                                }
                                let pt = TouchState::update_slot_smooth(max_x, max_y, s);
                                if active_count < 2 {
                                    active_pts[active_count] = pt;
                                }
                                active_count += 1;
                            }
                        }

                        // Reject immediately if Wacom pen is near/recent, >=3 contacts (palm/knuckles), or wide palm blob!
                        if palm_locked || palm_blob || active_count >= 3 {
                            t.suppressed_by_palm = true;
                        }

                        if active_count == 2 {
                            t.session_active = true;
                            t.had_multi = true;
                            t.single_last = None;

                            if !t.suppressed_by_palm {
                                let (x0, y0) = active_pts[0];
                                let (x1, y1) = active_pts[1];
                                let mx = 0.5 * (x0 + x1);
                                let my = 0.5 * (y0 + y1);
                                let dist = (x1 - x0).hypot(y1 - y0);

                                if (65.0..=1250.0).contains(&dist) {
                                    let init_d = *t.init_pinch_dist.get_or_insert(dist);
                                    let prev_d = *t.prev_pinch_dist.get_or_insert(dist);
                                    if !t.pinch_committed
                                        && init_d > 40.0
                                        && (dist / init_d - 1.0).abs() >= 0.055
                                    {
                                        t.pinch_committed = true;
                                    }
                                    if t.pinch_committed && prev_d > 40.0 {
                                        let ratio = dist / prev_d;
                                        if (ratio - 1.0).abs() >= 0.012 {
                                            out.push(InputEvent::PinchZoom {
                                                scale_ratio: ratio,
                                                center_x: mx,
                                                center_y: my,
                                            });
                                            t.prev_pinch_dist = Some(dist);
                                            t.gesture_moved = true;
                                        }
                                    }
                                }
                            }
                        } else if active_count == 1 {
                            t.session_active = true;
                            t.prev_pinch_dist = None;
                            let (x, y) = active_pts[0];
                            if !t.had_multi && !t.suppressed_by_palm {
                                if let Some((sx0, sy0)) = t.single_start {
                                    let dx0 = x - sx0;
                                    let dy0 = y - sy0;
                                    if dx0 * dx0 + dy0 * dy0 >= 32.0 * 32.0 {
                                        // Single-finger drag is ignored (cancels tap, emits NO pan!).
                                        t.gesture_moved = true;
                                    }
                                    t.single_last = Some((x, y));
                                } else {
                                    t.single_start = Some((x, y));
                                    t.single_last = Some((x, y));
                                }
                            }
                        } else if t.session_active {
                            if !t.suppressed_by_palm && !t.gesture_moved && !t.had_multi {
                                if let Some((lx, ly)) = t.single_last {
                                    out.push(InputEvent::TouchTap {
                                        x: lx.round() as u32,
                                        y: ly.round() as u32,
                                    });
                                }
                            } else if !t.suppressed_by_palm && t.pinch_committed {
                                out.push(InputEvent::TouchGestureEnd);
                            }
                            t.session_active = false;
                            t.suppressed_by_palm = false;
                            t.pinch_committed = false;
                            t.gesture_moved = false;
                            t.had_multi = false;
                            t.single_start = None;
                            t.single_last = None;
                            t.init_pinch_dist = None;
                            t.prev_pinch_dist = None;
                        }
                    }
                    _ => {}
                }
            }
        }

        // 3. Physical GPIO buttons (Left, Home, Right, Power)
        if let Some(b) = &mut self.buttons {
            self.ev_buf.clear();
            read_input_events(b, &mut self.ev_buf);
            for &ev in &self.ev_buf {
                if ev.type_ == EV_KEY && ev.value == 1 {
                    match ev.code {
                        KEY_LEFT => out.push(InputEvent::ButtonPress(PhysicalButton::Left)),
                        KEY_HOME => out.push(InputEvent::ButtonPress(PhysicalButton::Home)),
                        KEY_RIGHT => out.push(InputEvent::ButtonPress(PhysicalButton::Right)),
                        KEY_POWER => out.push(InputEvent::ButtonPress(PhysicalButton::Power)),
                        _ => {}
                    }
                }
            }
        }

        Ok(())
    }

    fn battery_percent(&self) -> Option<u8> {
        let paths = [
            "/sys/class/power_supply/bq27441-0/capacity",
            "/sys/class/power_supply/max77818_battery/capacity",
        ];
        for p in paths {
            if let Ok(text) = std::fs::read_to_string(p) {
                if let Ok(v) = text.trim().parse::<u8>() {
                    return Some(v.min(100));
                }
            }
        }
        None
    }

    fn suspend(&mut self) -> Result<bool> {
        // 1. Wait for the last EPDC e-ink display update marker + 50ms settle so the
        //    sleep screen waveform completes cleanly before the SoC suspends to RAM.
        if let Some(m) = self.last_large_marker.take() {
            self.wait_for_marker(m);
        }
        if let Some(m) = self.last_sent_marker.take() {
            self.wait_for_marker(m);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));

        // 2. Wait up to 500ms for Power key release so releasing it mid-suspend cannot trigger
        //    a gpio-keys wakeup interrupt (EBUSY / instant wake), then drain pending evdev events.
        if let Some(b) = &self.buttons {
            wait_for_power_release(b, 500);
        }
        if let Some(w) = &self.wacom {
            drain_evdev_fd(w.file.as_raw_fd());
        }
        if let Some(t) = &self.touch {
            drain_evdev_fd(t.file.as_raw_fd());
        }
        if let Some(b) = &self.buttons {
            drain_evdev_fd(b.as_raw_fd());
        }

        // 3. Flush all filesystem buffers (including /home/root/.kainote_journal) to NAND/eMMC.
        unsafe {
            libc::sync();
        }

        // 4. Enter Linux suspend-to-RAM; blocks in the kernel until Power is pressed to wake.
        std::fs::write("/sys/power/state", b"mem\n")
            .context("failed to write mem to /sys/power/state")?;

        // 5. Upon wake: wait up to 400ms until Power is released + settle, drain evdev fds, and reset
        //    all input state so the wake Power press cannot re-trigger sleep and no phantom state remains.
        if let Some(b) = &self.buttons {
            wait_for_power_release(b, 400);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        if let Some(b) = &self.buttons {
            drain_evdev_fd(b.as_raw_fd());
        }
        if let Some(t) = &mut self.touch {
            drain_evdev_fd(t.file.as_raw_fd());
            t.cur_slot = 0;
            t.slot_valid = true;
            t.slots = [TouchSlot::default(); MAX_MT_SLOTS];
            t.session_active = false;
            t.suppressed_by_palm = false;
            t.pinch_committed = false;
            t.gesture_moved = false;
            t.had_multi = false;
            t.single_start = None;
            t.single_last = None;
            t.init_pinch_dist = None;
            t.prev_pinch_dist = None;
        }
        if let Some(w) = &mut self.wacom {
            drain_evdev_fd(w.file.as_raw_fd());
            w.raw_x = 0;
            w.raw_y = 0;
            w.raw_pressure = 0;
            w.pen_prox = false;
            w.touching = false;
            w.was_touching = false;
            w.rubber_active = false;
            w.last_active = None;
        }
        self.ev_buf.clear();

        Ok(true)
    }
}

fn wait_for_power_release(buttons: &File, max_wait_ms: u64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(max_wait_ms);
    loop {
        let mut key_bits = [0u8; 96];
        let rc = unsafe {
            libc::ioctl(
                buttons.as_raw_fd(),
                eviocgkey(key_bits.len()),
                key_bits.as_mut_ptr(),
            )
        };
        if rc < 0 || !test_key_bit(&key_bits, KEY_POWER) {
            break;
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn drain_evdev_fd(fd: libc::c_int) {
    let mut buf = [0u8; 64 * 24];
    loop {
        let rc = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if rc > 0 {
            continue;
        }
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
        }
        break;
    }
}

fn read_input_events(file: &mut File, out: &mut Vec<KernelInputEvent>) {
    let ev_size = std::mem::size_of::<KernelInputEvent>();
    let mut buf = [0u8; 64 * 24];
    loop {
        match file.read(&mut buf) {
            Ok(n) if n >= ev_size => {
                let count = n / ev_size;
                for i in 0..count {
                    let mut ev = std::mem::MaybeUninit::<KernelInputEvent>::zeroed();
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            buf.as_ptr().add(i * ev_size),
                            ev.as_mut_ptr() as *mut u8,
                            ev_size,
                        );
                        out.push(ev.assume_init());
                    }
                }
                if n < buf.len() {
                    break;
                }
            }
            _ => break,
        }
    }
}

fn query_abs_max(file: &File, axis: u16, fallback: f32) -> f32 {
    let mut info = InputAbsInfo::default();
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), eviocgabs(axis), &mut info) };
    if rc >= 0 && info.maximum > 0 {
        info.maximum as f32
    } else {
        fallback
    }
}

fn open_nonblock(path: &Path) -> Option<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()
}

fn discover_input_devices() -> (Option<WacomState>, Option<TouchState>, Option<File>) {
    let mut wacom = None;
    let mut touch = None;
    let mut buttons = None;

    for idx in 0..8 {
        let name_path = format!("/sys/class/input/event{idx}/device/name");
        let dev_path = format!("/dev/input/event{idx}");
        let Ok(name) = std::fs::read_to_string(&name_path) else {
            continue;
        };
        let lower = name.trim().to_ascii_lowercase();
        let Some(file) = open_nonblock(Path::new(&dev_path)) else {
            continue;
        };

        if lower.contains("wacom") && wacom.is_none() {
            let max_x = query_abs_max(&file, ABS_X, 20967.0);
            let max_y = query_abs_max(&file, ABS_Y, 15725.0);
            let max_pressure = query_abs_max(&file, ABS_PRESSURE, 4095.0);
            eprintln!(
                "[rm1] wacom={dev_path} ({}) max=({max_x},{max_y}) p={max_pressure}",
                name.trim()
            );
            wacom = Some(WacomState {
                file,
                max_x,
                max_y,
                max_pressure,
                raw_x: 0,
                raw_y: 0,
                raw_pressure: 0,
                pen_prox: false,
                touching: false,
                was_touching: false,
                rubber_active: false,
                last_active: None,
            });
        } else if (lower.contains("cyttsp") || lower.contains("touch")) && touch.is_none() {
            let max_x = query_abs_max(&file, ABS_MT_POSITION_X, 767.0);
            let max_y = query_abs_max(&file, ABS_MT_POSITION_Y, 1023.0);
            let max_major = query_abs_max(&file, ABS_MT_TOUCH_MAJOR, 255.0);
            eprintln!(
                "[rm1] touch={dev_path} ({}) max=({max_x},{max_y}) major={max_major}",
                name.trim()
            );
            touch = Some(TouchState {
                file,
                max_x,
                max_y,
                max_major,
                cur_slot: 0,
                slot_valid: true,
                slots: [TouchSlot::default(); MAX_MT_SLOTS],
                session_active: false,
                suppressed_by_palm: false,
                pinch_committed: false,
                gesture_moved: false,
                had_multi: false,
                single_start: None,
                single_last: None,
                init_pinch_dist: None,
                prev_pinch_dist: None,
            });
        } else if (lower.contains("gpio") || lower.contains("keys")) && buttons.is_none() {
            eprintln!("[rm1] buttons={dev_path} ({})", name.trim());
            buttons = Some(file);
        }
    }

    (wacom, touch, buttons)
}

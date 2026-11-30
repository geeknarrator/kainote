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

// NXP i.MX6 EPDC MXCFB_SEND_UPDATE ioctl (72-byte v2 struct & 64-byte v1 fallback)
const MXCFB_SEND_UPDATE_V2: libc::Ioctl = 0x4048_462e_u32 as libc::Ioctl;
const MXCFB_SEND_UPDATE_V1: libc::Ioctl = 0x4040_462e_u32 as libc::Ioctl;

const WAVEFORM_MODE_INIT: u32 = 0x0;
const WAVEFORM_MODE_DU: u32 = 0x1;
const WAVEFORM_MODE_GC16: u32 = 0x2;
const WAVEFORM_MODE_GL16: u32 = 0x3;
const WAVEFORM_MODE_A2: u32 = 0x4;

const UPDATE_MODE_PARTIAL: u32 = 0x0;
const UPDATE_MODE_FULL: u32 = 0x1;
const TEMP_USE_AMBIENT: i32 = 0x1001;
const EPDC_FLAG_FORCE_MONOCHROME: u32 = 0x01;

// Linux evdev constants
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;

const BTN_TOUCH: u16 = 0x14a;
const BTN_TOOL_RUBBER: u16 = 0x141;
const KEY_HOME: u16 = 102;
const KEY_LEFT: u16 = 105;
const KEY_RIGHT: u16 = 106;
const KEY_POWER: u16 = 116;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_PRESSURE: u16 = 0x18;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;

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
    touching: bool,
    was_touching: bool,
    rubber_active: bool,
}

struct TouchState {
    file: File,
    max_x: f32,
    max_y: f32,
    cur_x: i32,
    cur_y: i32,
    down: bool,
}

pub struct Rm1Backend {
    fb_file: File,
    fb_ptr: *mut u8,
    fb_len: usize,
    line_length: usize,
    bpp: u32,
    marker: u32,
    use_v1_ioctl: bool,
    /// Cached grayscale shadow of what is currently in `/dev/fb0` (enables fast row-diff skipping).
    shadow_gray: Vec<u8>,
    shadow_valid: bool,
    /// L1-cached RGB565 row staging buffer for burst `memcpy` writes to uncached `/dev/fb0`.
    row_buf: Vec<u16>,
    /// Counts `GL16` full-ish refreshes since the last `GC16` clean-up to keep ghosting at zero.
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

        let (waveform, update_mode, flags) = match mode {
            // A2 + FORCE_MONOCHROME is the fastest e-ink waveform (~100ms) for silky pen strokes.
            RefreshMode::FastInk => (
                WAVEFORM_MODE_A2,
                UPDATE_MODE_PARTIAL,
                EPDC_FLAG_FORCE_MONOCHROME,
            ),
            // GL16 (~260ms) renders crisp 16-level grayscale UI/text with zero black flash
            // (unlike 1-bit DU, GL16 never corrupts anti-aliased fonts or gray card backgrounds).
            RefreshMode::FastUi => {
                let large = rect.width * rect.height > (DISPLAY_WIDTH * DISPLAY_HEIGHT) / 3;
                if large && self.gl16_since_gc16 >= 7 {
                    self.gl16_since_gc16 = 0;
                    (WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL, 0)
                } else {
                    if large {
                        self.gl16_since_gc16 = self.gl16_since_gc16.saturating_add(1);
                    }
                    (WAVEFORM_MODE_GL16, UPDATE_MODE_PARTIAL, 0)
                }
            }
            // GC16 partial (~420ms) guarantees zero ghosting/bleed-through when opening/closing overlays.
            RefreshMode::Crisp => {
                self.gl16_since_gc16 = 0;
                (WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL, 0)
            }
            RefreshMode::FullClear => {
                self.gl16_since_gc16 = 0;
                (WAVEFORM_MODE_GC16, UPDATE_MODE_FULL, 0)
            }
        };
        self.marker = self.marker.wrapping_add(1).max(1);

        let fd = self.fb_file.as_raw_fd();
        if !self.use_v1_ioctl {
            let data = MxcfbUpdateDataV2 {
                update_region: rect,
                waveform_mode: waveform,
                update_mode,
                update_marker: self.marker,
                temp: TEMP_USE_AMBIENT,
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
            temp: TEMP_USE_AMBIENT,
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

        let cw = canvas.width as usize;
        let force_all = mode == RefreshMode::FullClear || !self.shadow_valid;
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
                    (EV_KEY, BTN_TOUCH) => w.touching = ev.value != 0,
                    (EV_KEY, BTN_TOOL_RUBBER) => w.rubber_active = ev.value != 0,
                    (EV_SYN, 0) => {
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

        // 2. Capacitive touchscreen (cyttsp5_mt)
        if let Some(t) = &mut self.touch {
            self.ev_buf.clear();
            read_input_events(&mut t.file, &mut self.ev_buf);
            for &ev in &self.ev_buf {
                match (ev.type_, ev.code) {
                    (EV_ABS, ABS_MT_POSITION_X) => t.cur_x = ev.value,
                    (EV_ABS, ABS_MT_POSITION_Y) => t.cur_y = ev.value,
                    (EV_ABS, ABS_MT_TRACKING_ID) => {
                        if ev.value >= 0 {
                            t.down = true;
                        } else if t.down {
                            t.down = false;
                            // rM1 cyttsp5_mt portrait mapping (inverted on both axes).
                            let x = (((t.max_x - t.cur_x as f32) / t.max_x) * DISPLAY_WIDTH as f32)
                                .clamp(0.0, (DISPLAY_WIDTH - 1) as f32)
                                as u32;
                            let y = (((t.max_y - t.cur_y as f32) / t.max_y) * DISPLAY_HEIGHT as f32)
                                .clamp(0.0, (DISPLAY_HEIGHT - 1) as f32)
                                as u32;
                            out.push(InputEvent::TouchTap { x, y });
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
                touching: false,
                was_touching: false,
                rubber_active: false,
            });
        } else if (lower.contains("cyttsp") || lower.contains("touch")) && touch.is_none() {
            let max_x = query_abs_max(&file, ABS_MT_POSITION_X, 767.0);
            let max_y = query_abs_max(&file, ABS_MT_POSITION_Y, 1023.0);
            eprintln!(
                "[rm1] touch={dev_path} ({}) max=({max_x},{max_y})",
                name.trim()
            );
            touch = Some(TouchState {
                file,
                max_x,
                max_y,
                cur_x: 0,
                cur_y: 0,
                down: false,
            });
        } else if (lower.contains("gpio") || lower.contains("keys")) && buttons.is_none() {
            eprintln!("[rm1] buttons={dev_path} ({})", name.trim());
            buttons = Some(file);
        }
    }

    (wacom, touch, buttons)
}

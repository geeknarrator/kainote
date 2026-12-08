//! Shared Linux ARMv7 `evdev` reader, sysfs input discovery, and MT Protocol B adapter.

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::touch::{MtSlotTracker, TouchPolicy, TouchTransform};
use crate::InputEvent;

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_ABS: u16 = 0x03;

pub const SYN_REPORT: u16 = 0;
pub const SYN_DROPPED: u16 = 3;

pub const BTN_TOOL_PEN: u16 = 0x140;
pub const BTN_TOOL_RUBBER: u16 = 0x141;
pub const BTN_TOUCH: u16 = 0x14a;
pub const KEY_HOME: u16 = 102;
pub const KEY_LEFT: u16 = 105;
pub const KEY_RIGHT: u16 = 106;
pub const KEY_POWER: u16 = 116;

pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_PRESSURE: u16 = 0x18;
pub const ABS_MT_SLOT: u16 = 0x2f;
pub const ABS_MT_TOUCH_MAJOR: u16 = 0x30;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;

const EVIOCGRAB: libc::Ioctl = 0x4004_4590_u32 as libc::Ioctl;

/// Exact 32-bit ARMv7 Linux kernel `struct input_event` layout (16 bytes).
/// Crucial: musl 1.2+ on ARMv7 uses 64-bit `time_t` (making `libc::input_event` 24 bytes),
/// while Linux ARMv7 `/dev/input/event*` ALWAYS emits 16-byte structs.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KernelInputEvent {
    #[cfg(target_pointer_width = "32")]
    pub tv_sec: u32,
    #[cfg(target_pointer_width = "32")]
    pub tv_usec: u32,
    #[cfg(target_pointer_width = "64")]
    pub tv_sec: u64,
    #[cfg(target_pointer_width = "64")]
    pub tv_usec: u64,
    pub type_: u16,
    pub code: u16,
    pub value: i32,
}

#[repr(C)]
#[derive(Default)]
pub struct InputAbsInfo {
    pub value: i32,
    pub minimum: i32,
    pub maximum: i32,
    pub fuzz: i32,
    pub flat: i32,
    pub resolution: i32,
}

pub fn eviocgabs(axis: u16) -> libc::Ioctl {
    ((2u32 << 30) | (24u32 << 16) | ((b'E' as u32) << 8) | (0x40 + axis as u32)) as libc::Ioctl
}

pub fn eviocgkey(len: usize) -> libc::Ioctl {
    ((2u32 << 30) | ((len as u32) << 16) | ((b'E' as u32) << 8) | 0x18) as libc::Ioctl
}

#[inline]
pub fn test_key_bit(bits: &[u8], code: u16) -> bool {
    let idx = (code as usize) / 8;
    idx < bits.len() && (bits[idx] & (1u8 << (code & 7))) != 0
}

pub fn open_nonblock(path: &Path) -> Option<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()
}

/// Acquires an exclusive kernel `EVIOCGRAB` on `file` so background UI servers (e.g. Kindle Xorg)
/// do not receive phantom touches or button presses while Kainote is running.
pub fn grab_evdev(file: &File) -> bool {
    set_evdev_grab(file, true)
}

/// Takes (`grab = true`) or releases (`grab = false`) the exclusive `EVIOCGRAB` on `file`.
/// Used by the Kindle overlay, which shares the touchscreen with the stock reader and only
/// takes it while you write on a page.
pub fn set_evdev_grab(file: &File, grab: bool) -> bool {
    let arg: libc::c_int = i32::from(grab);
    unsafe { libc::ioctl(file.as_raw_fd(), EVIOCGRAB, arg) == 0 }
}

pub fn query_abs_info(file: &File, axis: u16) -> Option<InputAbsInfo> {
    let mut info = InputAbsInfo::default();
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), eviocgabs(axis), &mut info) };
    (rc >= 0).then_some(info)
}

pub fn query_abs_bounds(file: &File, axis: u16, def_min: i32, def_max: i32) -> (i32, i32) {
    if let Some(info) = query_abs_info(file, axis) {
        if info.maximum > info.minimum {
            return (info.minimum, info.maximum);
        }
    }
    (def_min, def_max)
}

pub fn query_abs_max(file: &File, axis: u16, fallback: f32) -> f32 {
    if let Some(info) = query_abs_info(file, axis) {
        if info.maximum > 0 {
            return info.maximum as f32;
        }
    }
    fallback
}

pub fn wait_for_power_release(buttons: &File, max_wait_ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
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
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn drain_evdev_fd(fd: libc::c_int) {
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

pub fn read_input_events(file: &mut File, out: &mut Vec<KernelInputEvent>) {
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

pub fn poll_fds(fds: &[libc::c_int], timeout_ms: i32) {
    let mut pollfds = [libc::pollfd {
        fd: -1,
        events: libc::POLLIN,
        revents: 0,
    }; 4];
    let mut count = 0usize;
    for &fd in fds {
        if fd >= 0 && count < pollfds.len() {
            pollfds[count].fd = fd;
            count += 1;
        }
    }
    if count > 0 {
        unsafe {
            libc::poll(pollfds.as_mut_ptr(), count as libc::nfds_t, timeout_ms);
        }
    } else if timeout_ms > 0 {
        std::thread::sleep(Duration::from_millis(timeout_ms as u64));
    }
}

pub struct ScannedInput {
    pub dev_path: String,
    pub name: String,
    pub lower: String,
    pub file: File,
}

/// Scans `/sys/class/input/event0..15/device/name` and opens readable non-blocking evdev handles.
pub fn scan_input_devices() -> Vec<ScannedInput> {
    let mut out = Vec::new();
    for idx in 0..16 {
        let name_path = format!("/sys/class/input/event{idx}/device/name");
        let dev_path = format!("/dev/input/event{idx}");
        let Ok(name) = std::fs::read_to_string(&name_path) else {
            continue;
        };
        let trimmed = name.trim().to_string();
        let lower = trimmed.to_ascii_lowercase();
        let Some(file) = open_nonblock(Path::new(&dev_path)) else {
            continue;
        };
        out.push(ScannedInput {
            dev_path,
            name: trimmed,
            lower,
            file,
        });
    }
    out
}

/// Multi-touch Protocol B evdev reader wrapping `MtSlotTracker`.
pub struct EvdevTouchDevice {
    pub file: File,
    pub tracker: MtSlotTracker,
}

impl EvdevTouchDevice {
    #[allow(clippy::too_many_arguments)]
    pub fn from_file(
        file: File,
        disp_w: u32,
        disp_h: u32,
        def_max_x: i32,
        def_max_y: i32,
        transform: TouchTransform,
        policy: TouchPolicy,
        label: &str,
        name: &str,
        dev_path: &str,
    ) -> Self {
        let (min_x, max_x) = query_abs_bounds(&file, ABS_MT_POSITION_X, 0, def_max_x);
        let (min_y, max_y) = query_abs_bounds(&file, ABS_MT_POSITION_Y, 0, def_max_y);
        let max_major = query_abs_max(&file, ABS_MT_TOUCH_MAJOR, 255.0);
        eprintln!(
            "[{label}] touch={dev_path} ({name}) x=({min_x}..{max_x}) y=({min_y}..{max_y}) major={max_major}"
        );
        Self {
            file,
            tracker: MtSlotTracker::new(
                disp_w, disp_h, min_x, max_x, min_y, max_y, max_major, transform, policy,
            ),
        }
    }

    pub fn set_policy(&mut self, policy: TouchPolicy) {
        self.tracker.set_policy(policy);
    }

    pub fn fd(&self) -> libc::c_int {
        self.file.as_raw_fd()
    }

    pub fn poll(
        &mut self,
        ev_buf: &mut Vec<KernelInputEvent>,
        palm_locked: bool,
        out: &mut Vec<InputEvent>,
    ) {
        if palm_locked {
            self.tracker.suppress_current_session();
        }
        ev_buf.clear();
        read_input_events(&mut self.file, ev_buf);
        for &ev in ev_buf.iter() {
            match (ev.type_, ev.code) {
                (EV_ABS, ABS_MT_SLOT) => self.tracker.on_slot(ev.value),
                (EV_ABS, ABS_MT_TRACKING_ID) => self.tracker.on_tracking_id(ev.value),
                (EV_ABS, ABS_MT_TOUCH_MAJOR) => self.tracker.on_touch_major(ev.value),
                (EV_ABS, ABS_MT_POSITION_X) => self.tracker.on_pos_x(ev.value),
                (EV_ABS, ABS_MT_POSITION_Y) => self.tracker.on_pos_y(ev.value),
                (EV_SYN, SYN_DROPPED) => self.tracker.on_syn_dropped(out),
                (EV_SYN, SYN_REPORT) => {
                    self.tracker.on_syn_report(Instant::now(), palm_locked, out);
                }
                _ => {}
            }
        }
    }

    pub fn reset_after_wake(&mut self) {
        drain_evdev_fd(self.file.as_raw_fd());
        self.tracker.reset_all();
    }
}

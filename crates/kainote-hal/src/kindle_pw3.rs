//! Native Kindle Paperwhite 3 (PW3 / 7th Gen / `G090G1`) Linux hardware backend:
//! - Direct `/dev/fb0` 8bpp grayscale mmap (`1072x1448`, `stride = 1088`) + `MXCFB_SEND_UPDATE_V1`
//! - `cyttsp4_mt` capacitive touchscreen with Read (`TouchTap`/`TouchPan`/`PinchZoom`) and
//!   Draw (`PenDown`/`PenMove`/`PenUp`/`PenCancel` + velocity smoothing) modes via `linux_evdev`
//! - `max77696-onkey` Power button + `max77696-bl` frontlight + `max77696-battery` fuel gauge

use std::fs::File;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use kainote_protocol::{DeviceProfile, Rect};

use crate::linux_evdev::{
    drain_evdev_fd, grab_evdev, poll_fds, read_input_events, scan_input_devices, set_evdev_grab,
    wait_for_power_release, EvdevTouchDevice, KernelInputEvent, EV_KEY, KEY_POWER,
};
use crate::linux_fb::{EpdcConfig, LinuxFb};
use crate::touch::{TouchPolicy, TouchTransform};
use crate::{Canvas, InputEvent, PhysicalButton, PlatformBackend, RefreshMode};

struct FrontlightSysfs {
    brightness_path: PathBuf,
    max_brightness: u32,
}

impl FrontlightSysfs {
    fn discover() -> Option<Self> {
        let primary = Path::new("/sys/class/backlight/max77696-bl");
        if primary.join("brightness").exists() {
            return Some(Self::from_dir(primary));
        }
        if let Ok(entries) = std::fs::read_dir("/sys/class/backlight") {
            for entry in entries.flatten() {
                let dir = entry.path();
                if dir.join("brightness").exists() {
                    return Some(Self::from_dir(&dir));
                }
            }
        }
        None
    }

    fn from_dir(dir: &Path) -> Self {
        let max_brightness = std::fs::read_to_string(dir.join("max_brightness"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(4095);
        Self {
            brightness_path: dir.join("brightness"),
            max_brightness,
        }
    }

    fn read_percent(&self) -> Option<u8> {
        let raw = std::fs::read_to_string(&self.brightness_path)
            .ok()?
            .trim()
            .parse::<u32>()
            .ok()?;
        Some(raw_to_percent(raw, self.max_brightness))
    }

    fn write_percent(&self, pct: u8) -> Result<()> {
        let raw = percent_to_raw(pct, self.max_brightness);
        std::fs::write(&self.brightness_path, raw.to_string().as_bytes()).with_context(|| {
            format!(
                "failed to set frontlight via {}",
                self.brightness_path.display()
            )
        })
    }
}

fn percent_to_raw(pct: u8, max_val: u32) -> u32 {
    if pct == 0 || max_val == 0 {
        return 0;
    }
    let clamped = pct.min(100) as f32 / 100.0;
    ((clamped * clamped * max_val as f32).round() as u32).clamp(1, max_val)
}

fn raw_to_percent(raw: u32, max_val: u32) -> u8 {
    if raw == 0 || max_val == 0 {
        return 0;
    }
    let frac = (raw.min(max_val) as f32 / max_val as f32).sqrt();
    ((frac * 100.0).round() as u8).clamp(1, 100)
}

pub struct KindlePw3Backend {
    profile: DeviceProfile,
    fb: LinuxFb,
    ev_buf: Vec<KernelInputEvent>,
    touch: Option<EvdevTouchDevice>,
    buttons: Option<File>,
    frontlight: Option<FrontlightSysfs>,
}

impl KindlePw3Backend {
    pub fn open() -> Result<Self> {
        let grab = !matches!(
            std::env::var("KAINOTE_EVDEV_NO_GRAB").ok().as_deref(),
            Some("1") | Some("true")
        );
        Self::open_with_grab(grab)
    }

    /// Opens the screen and inputs without taking the touchscreen or buttons away from the
    /// stock Kindle UI. The overlay takes the touchscreen with `set_touch_grab` only while
    /// you write on a page.
    pub fn open_shared() -> Result<Self> {
        Self::open_with_grab(false)
    }

    fn open_with_grab(grab: bool) -> Result<Self> {
        let profile = DeviceProfile::KINDLE_PW3;
        let fb = LinuxFb::open(EpdcConfig::KINDLE_PW3)?;
        let (touch, buttons) = discover_pw3_inputs(profile, grab);
        let frontlight = FrontlightSysfs::discover();
        if let Some(fl) = &frontlight {
            eprintln!(
                "[pw3] frontlight={} (max={})",
                fl.brightness_path.display(),
                fl.max_brightness
            );
        }

        Ok(Self {
            profile,
            fb,
            ev_buf: Vec::with_capacity(64),
            touch,
            buttons,
            frontlight,
        })
    }

    /// Takes or releases the touchscreen. While taken, no other program (the stock reader)
    /// sees touches. Input queued before the change is dropped. Returns false if the kernel
    /// refused, or there is no touchscreen.
    pub fn set_touch_grab(&mut self, grab: bool) -> bool {
        let Some(t) = &mut self.touch else {
            return false;
        };
        let ok = set_evdev_grab(&t.file, grab);
        t.reset_after_wake();
        ok
    }

    /// Reads the current screen contents (as drawn by whichever program) into `canvas`.
    pub fn capture_screen(&mut self, canvas: &mut Canvas) -> Result<()> {
        self.fb.capture(canvas)
    }

    /// Waits until the panel has finished every update Kainote sent.
    pub fn wait_for_screen(&mut self) {
        self.fb.wait_all_pending();
    }

    /// Drops queued power button events.
    pub fn drain_buttons(&mut self) {
        if let Some(b) = &self.buttons {
            drain_evdev_fd(b.as_raw_fd());
        }
    }
}

impl PlatformBackend for KindlePw3Backend {
    fn profile(&self) -> DeviceProfile {
        self.profile
    }

    fn set_touch_draw_mode(&mut self, enabled: bool) {
        if let Some(t) = &mut self.touch {
            let policy = if enabled {
                TouchPolicy::CapacitiveDraw
            } else {
                TouchPolicy::CapacitiveRead
            };
            t.set_policy(policy);
        }
    }

    fn frontlight_percent(&self) -> Option<u8> {
        self.frontlight
            .as_ref()
            .and_then(FrontlightSysfs::read_percent)
    }

    fn set_frontlight_percent(&mut self, pct: u8) -> Result<()> {
        if let Some(fl) = &self.frontlight {
            fl.write_percent(pct)?;
        }
        Ok(())
    }

    fn present(&mut self, canvas: &Canvas, region: Rect, mode: RefreshMode) -> Result<()> {
        self.fb.present(canvas, region, mode)
    }

    fn wait_for_events(&mut self, timeout_ms: i32) {
        let mut fds = [-1i32; 2];
        let mut count = 0usize;
        if let Some(t) = &self.touch {
            fds[count] = t.fd();
            count += 1;
        }
        if let Some(b) = &self.buttons {
            fds[count] = b.as_raw_fd();
            count += 1;
        }
        poll_fds(&fds[..count], timeout_ms);
    }

    fn poll_events(&mut self, out: &mut Vec<InputEvent>) -> Result<()> {
        if let Some(t) = &mut self.touch {
            t.poll(&mut self.ev_buf, false, out);
        }

        if let Some(b) = &mut self.buttons {
            self.ev_buf.clear();
            read_input_events(b, &mut self.ev_buf);
            for &ev in &self.ev_buf {
                if ev.type_ == EV_KEY && ev.value == 1 && ev.code == KEY_POWER {
                    out.push(InputEvent::ButtonPress(PhysicalButton::Power));
                }
            }
        }

        Ok(())
    }

    fn battery_percent(&self) -> Option<u8> {
        let paths = [
            "/sys/class/power_supply/max77696-battery/capacity",
            "/sys/class/power_supply/max77696_battery/capacity",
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
        self.fb.wait_all_pending();
        std::thread::sleep(Duration::from_millis(50));

        let saved_fl = self.frontlight_percent();
        if let Some(fl) = &self.frontlight {
            let _ = fl.write_percent(0);
        }

        if let Some(b) = &self.buttons {
            wait_for_power_release(b, 500);
            drain_evdev_fd(b.as_raw_fd());
        }
        if let Some(t) = &self.touch {
            drain_evdev_fd(t.fd());
        }

        unsafe {
            libc::sync();
        }

        let suspend_res = std::fs::write("/sys/power/state", b"mem\n")
            .context("failed to write mem to /sys/power/state");

        if let (Some(fl), Some(pct)) = (&self.frontlight, saved_fl) {
            let _ = fl.write_percent(pct);
        }

        suspend_res?;

        if let Some(b) = &self.buttons {
            wait_for_power_release(b, 400);
        }
        std::thread::sleep(Duration::from_millis(50));
        if let Some(b) = &self.buttons {
            drain_evdev_fd(b.as_raw_fd());
        }
        if let Some(t) = &mut self.touch {
            t.reset_after_wake();
        }
        self.ev_buf.clear();

        Ok(true)
    }
}

fn discover_pw3_inputs(
    profile: DeviceProfile,
    grab: bool,
) -> (Option<EvdevTouchDevice>, Option<File>) {
    let mut touch = None;
    let mut buttons = None;

    for dev in scan_input_devices() {
        if (dev.lower.contains("cyttsp") || dev.lower.contains("touch")) && touch.is_none() {
            let grabbed = if grab { grab_evdev(&dev.file) } else { false };
            eprintln!("[pw3] touch grab={grabbed}");
            let transform = TouchTransform::from_env(TouchTransform::KINDLE_PW3);
            touch = Some(EvdevTouchDevice::from_file(
                dev.file,
                profile.width,
                profile.height,
                (profile.width - 1) as i32,
                (profile.height - 1) as i32,
                transform,
                TouchPolicy::CapacitiveRead,
                "pw3",
                &dev.name,
                &dev.dev_path,
            ));
        } else if (dev.lower.contains("onkey")
            || dev.lower.contains("pwrkey")
            || dev.lower.contains("power")
            || dev.lower.contains("gpio")
            || dev.lower.contains("keys"))
            && buttons.is_none()
        {
            let grabbed = if grab { grab_evdev(&dev.file) } else { false };
            eprintln!(
                "[pw3] buttons={} ({}) grab={grabbed}",
                dev.dev_path, dev.name
            );
            buttons = Some(dev.file);
        }
    }

    (touch, buttons)
}

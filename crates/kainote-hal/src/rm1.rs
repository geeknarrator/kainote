//! Native reMarkable Linux hardware backend:
//! - Shared i.MX EPDC `/dev/fb0` driver via `linux_fb`
//! - Wacom EMR stylus (`BTN_TOOL_PEN`, `BTN_TOOL_RUBBER`, `ABS_PRESSURE`) with palm-rejection cooldown
//! - Capacitive MT touch (`StrictTapAndPinch`) and GPIO keys via `linux_evdev`
//! - Battery status from `/sys/class/power_supply/bq27441-0/capacity`

use std::fs::File;
use std::os::unix::io::AsRawFd;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use kainote_protocol::{DeviceId, DeviceProfile, Rect};

use crate::linux_evdev::{
    drain_evdev_fd, eviocgabs, eviocgkey, poll_fds, query_abs_max, read_input_events,
    scan_input_devices, test_key_bit, wait_for_power_release, EvdevTouchDevice, InputAbsInfo,
    KernelInputEvent, ABS_PRESSURE, ABS_X, ABS_Y, BTN_TOOL_PEN, BTN_TOOL_RUBBER, BTN_TOUCH, EV_ABS,
    EV_KEY, EV_SYN, KEY_HOME, KEY_LEFT, KEY_POWER, KEY_RIGHT, SYN_DROPPED, SYN_REPORT,
};
use crate::linux_fb::{EpdcConfig, LinuxFb};
use crate::touch::{TouchPolicy, TouchTransform};
use crate::{Canvas, InputEvent, PhysicalButton, PlatformBackend, RefreshMode};

/// Lock out all capacitive touch for 1.1s while and after the Wacom stylus is in hover/touch proximity.
const PALM_REJECT_COOLDOWN_MS: u128 = 1100;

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
    last_active: Option<Instant>,
}

pub struct Rm1Backend {
    profile: DeviceProfile,
    fb: LinuxFb,
    ev_buf: Vec<KernelInputEvent>,
    wacom: Option<WacomState>,
    touch: Option<EvdevTouchDevice>,
    buttons: Option<File>,
}

impl Rm1Backend {
    pub fn open() -> Result<Self> {
        Self::open_with_profile(DeviceProfile::RM1)
    }

    pub fn open_with_profile(profile: DeviceProfile) -> Result<Self> {
        let mut cfg = EpdcConfig::RM1;
        cfg.label = if profile.id == DeviceId::Rm2 {
            "rm2"
        } else {
            "rm1"
        };
        cfg.display_w = profile.width;
        cfg.display_h = profile.height;

        let fb = LinuxFb::open(cfg)?;
        eprintln!(
            "[{}] input_event_size={}",
            cfg.label,
            std::mem::size_of::<KernelInputEvent>()
        );
        let (wacom, touch, buttons) = discover_rm_inputs(profile, cfg.label);

        Ok(Self {
            profile,
            fb,
            ev_buf: Vec::with_capacity(64),
            wacom,
            touch,
            buttons,
        })
    }
}

impl PlatformBackend for Rm1Backend {
    fn profile(&self) -> DeviceProfile {
        self.profile
    }

    fn present(&mut self, canvas: &Canvas, region: Rect, mode: RefreshMode) -> Result<()> {
        self.fb.present(canvas, region, mode)
    }

    fn wait_for_events(&mut self, timeout_ms: i32) {
        let mut fds = [-1i32; 3];
        let mut count = 0usize;
        if let Some(w) = &self.wacom {
            fds[count] = w.file.as_raw_fd();
            count += 1;
        }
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
        let disp_w = self.profile.width;
        let disp_h = self.profile.height;

        // 1. Wacom EMR stylus (reuses self.ev_buf -> zero heap allocations)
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
                        w.last_active = Some(Instant::now());
                    }
                    (EV_KEY, BTN_TOUCH) => {
                        w.touching = ev.value != 0;
                        w.last_active = Some(Instant::now());
                    }
                    (EV_KEY, BTN_TOOL_RUBBER) => {
                        w.rubber_active = ev.value != 0;
                        if !w.pen_prox && !w.rubber_active {
                            w.touching = false;
                            w.raw_pressure = 0;
                        }
                        w.last_active = Some(Instant::now());
                    }
                    (EV_SYN, SYN_DROPPED) => {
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
                            w.last_active = Some(Instant::now());
                        }
                        let dx = (w.raw_y as f32 / w.max_y) * disp_w as f32;
                        let dy = ((w.max_x - w.raw_x as f32) / w.max_x) * disp_h as f32;
                        let x = dx.clamp(0.0, (disp_w - 1) as f32);
                        let y = dy.clamp(0.0, (disp_h - 1) as f32);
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

        // 2. Capacitive touchscreen (strict palm rejection: taps & 2-finger pinch-zoom only)
        if let Some(t) = &mut self.touch {
            t.poll(&mut self.ev_buf, palm_locked, out);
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
        self.fb.wait_all_pending();
        std::thread::sleep(Duration::from_millis(50));

        if let Some(b) = &self.buttons {
            wait_for_power_release(b, 500);
        }
        if let Some(w) = &self.wacom {
            drain_evdev_fd(w.file.as_raw_fd());
        }
        if let Some(t) = &self.touch {
            drain_evdev_fd(t.fd());
        }
        if let Some(b) = &self.buttons {
            drain_evdev_fd(b.as_raw_fd());
        }

        unsafe {
            libc::sync();
        }

        std::fs::write("/sys/power/state", b"mem\n")
            .context("failed to write mem to /sys/power/state")?;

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

fn discover_rm_inputs(
    profile: DeviceProfile,
    label: &str,
) -> (Option<WacomState>, Option<EvdevTouchDevice>, Option<File>) {
    let mut wacom = None;
    let mut touch = None;
    let mut buttons = None;

    for dev in scan_input_devices() {
        if dev.lower.contains("wacom") && wacom.is_none() {
            let max_x = query_abs_max(&dev.file, ABS_X, 20967.0);
            let max_y = query_abs_max(&dev.file, ABS_Y, 15725.0);
            let max_pressure = query_abs_max(&dev.file, ABS_PRESSURE, 4095.0);
            eprintln!(
                "[{label}] wacom={} ({}) max=({max_x},{max_y}) p={max_pressure}",
                dev.dev_path, dev.name
            );
            wacom = Some(WacomState {
                file: dev.file,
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
        } else if (dev.lower.contains("cyttsp") || dev.lower.contains("touch")) && touch.is_none() {
            let transform = TouchTransform::from_env(TouchTransform::RM1);
            touch = Some(EvdevTouchDevice::from_file(
                dev.file,
                profile.width,
                profile.height,
                767,
                1023,
                transform,
                TouchPolicy::StrictTapAndPinch,
                label,
                &dev.name,
                &dev.dev_path,
            ));
        } else if (dev.lower.contains("gpio") || dev.lower.contains("keys")) && buttons.is_none() {
            eprintln!("[{label}] buttons={} ({})", dev.dev_path, dev.name);
            buttons = Some(dev.file);
        }
    }

    (wacom, touch, buttons)
}

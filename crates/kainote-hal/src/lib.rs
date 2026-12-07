pub mod canvas;
pub mod font;
pub mod headless;
pub mod icons;
pub mod touch;

#[cfg(feature = "sim")]
pub mod sim;

#[cfg(target_os = "linux")]
pub mod kindle_pw3;
#[cfg(target_os = "linux")]
pub mod linux_evdev;
#[cfg(target_os = "linux")]
pub mod linux_fb;
#[cfg(target_os = "linux")]
pub mod rm1;

use anyhow::Result;
use kainote_protocol::{DeviceId, DeviceProfile, Rect};

pub use canvas::Canvas;
pub use font::{FontStyle, TextRenderer};

/// E-ink waveform refresh hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshMode {
    /// Fastest monochrome ink update (A2/DU monochrome on rM1, ~100ms — ONLY for small pen strokes).
    FastInk,
    /// Fast 16-level grayscale UI update (GC16_FAST on rM1, ~230ms, zero flash).
    FastUi,
    /// Ghost-compensated E-Ink REAGL 16-level grayscale update (GLR16 on rM1, zero black flash, zero blur!).
    Regal,
    /// High-quality clearing 16-level grayscale update (GC16 partial on rM1, ~420ms, for overlays).
    Crisp,
    /// Full anti-ghosting clear + grayscale redraw (GC16 full flash).
    FullClear,
}

/// Physical buttons on the reMarkable 1 chassis (mapped to keyboard in simulator).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhysicalButton {
    Left,
    Home,
    Right,
    Power,
}

/// Unified input events produced by both the Mac simulator and reMarkable 1 evdev driver.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InputEvent {
    PenDown {
        x: f32,
        y: f32,
        pressure: f32,
    },
    PenMove {
        x: f32,
        y: f32,
        pressure: f32,
    },
    PenUp,
    /// Cancels an in-progress pen stroke without committing (e.g. when a 2nd finger lands for pinch/pan).
    PenCancel,
    /// Simulator convenience: right-click drag acts as a quick eraser.
    AltEraserDown {
        x: f32,
        y: f32,
    },
    AltEraserMove {
        x: f32,
        y: f32,
    },
    AltEraserUp,
    TouchTap {
        x: u32,
        y: u32,
    },
    /// Two-finger capacitive pinch/spread zoom around display `(center_x, center_y)`.
    PinchZoom {
        scale_ratio: f32,
        center_x: f32,
        center_y: f32,
    },
    /// Capacitive finger pan delta `(dx, dy)` in display pixels while zoomed in.
    TouchPan {
        dx: f32,
        dy: f32,
    },
    /// All fingers lifted after a pinch or pan gesture (triggers grayscale settle).
    TouchGestureEnd,
    ButtonPress(PhysicalButton),
    /// Simulator keyboard shortcut to switch tools (0=Pen, 1=Highlighter, 2=Eraser).
    QuickTool(u8),
    /// Keyboard/simulator shortcut to toggle Read vs. Draw mode on non-EMR devices.
    ToggleTouchDraw,
    /// Simulator keyboard shortcut to force full refresh.
    ForceRefresh,
    Quit,
}

/// Platform backend implemented by Mac Simulator (`sim`), reMarkable (`rm1`), and Kindle PW3 (`kindle_pw3`).
pub trait PlatformBackend {
    /// Hardware profile (dimensions, DPI, stylus/frontlight/button capabilities) for this backend.
    fn profile(&self) -> DeviceProfile {
        DeviceProfile::RM1
    }

    /// Enables or disables single-finger drawing on capacitive-only (`!has_emr_stylus`) backends.
    fn set_touch_draw_mode(&mut self, _enabled: bool) {}

    /// Push a dirty region of the grayscale canvas to the physical or simulated display.
    fn present(&mut self, canvas: &Canvas, region: Rect, mode: RefreshMode) -> Result<()>;

    /// Poll pending input events without blocking excessively.
    fn poll_events(&mut self, out: &mut Vec<InputEvent>) -> Result<()>;

    /// Block efficiently until an input event arrives or `timeout_ms` elapses.
    /// On rM1/Kindle Linux this uses kernel `poll()` on evdev fds (<0.2ms wakeup, 0% idle CPU).
    fn wait_for_events(&mut self, timeout_ms: i32) {
        if timeout_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(timeout_ms as u64));
        }
    }

    /// Optional battery percentage (0..=100).
    fn battery_percent(&self) -> Option<u8> {
        None
    }

    /// Optional frontlight brightness percentage (0..=100) for frontlit devices.
    fn frontlight_percent(&self) -> Option<u8> {
        None
    }

    /// Adjusts frontlight brightness percentage (0..=100) if supported.
    fn set_frontlight_percent(&mut self, _percent: u8) -> Result<()> {
        Ok(())
    }

    /// Suspend hardware to RAM (`mem` -> `/sys/power/state` on rM1).
    /// Returns `Ok(true)` if the system actually suspended and just resumed,
    /// or `Ok(false)` on simulated/desktop backends where sleep is simulated in UI.
    fn suspend(&mut self) -> Result<bool> {
        Ok(false)
    }

    /// Whether the backend wants the main loop to sleep briefly when idle.
    fn is_open(&self) -> bool {
        true
    }
}

/// Identifies the Linux e-ink hardware model from SoC/devicetree/backlight/fb hints.
pub fn detect_device_from_hints(
    machine: Option<&str>,
    dt_model: Option<&str>,
    has_max77696_bl: bool,
    fb_dims: Option<(u32, u32)>,
) -> DeviceId {
    let combined =
        format!("{} {}", machine.unwrap_or(""), dt_model.unwrap_or("")).to_ascii_lowercase();

    if combined.contains("remarkable 2") || combined.contains("zero-sugar") {
        return DeviceId::Rm2;
    }
    if combined.contains("kindle")
        || combined.contains("wario")
        || combined.contains("pinot")
        || combined.contains("yoshi")
        || has_max77696_bl
        || fb_dims == Some((1072, 1448))
    {
        return DeviceId::KindlePw3;
    }
    DeviceId::Rm1
}

/// Auto-detects the running Linux e-ink device from `/sys`, `/proc/device-tree`, and `/dev/fb0`.
#[cfg(target_os = "linux")]
pub fn detect_linux_device() -> DeviceId {
    let machine = std::fs::read_to_string("/sys/devices/soc0/machine").ok();
    let dt_model = std::fs::read_to_string("/proc/device-tree/model").ok();
    let has_max77696_bl =
        std::path::Path::new("/sys/class/backlight/max77696-bl/brightness").exists();
    let fb_dims = linux_fb::probe_fb0_dimensions();
    detect_device_from_hints(
        machine.as_deref(),
        dt_model.as_deref(),
        has_max77696_bl,
        fb_dims,
    )
}

/// Opens the appropriate native Linux e-ink backend (`Rm1Backend` or `KindlePw3Backend`).
#[cfg(target_os = "linux")]
pub fn open_linux_backend(requested: Option<DeviceId>) -> Result<Box<dyn PlatformBackend>> {
    let id = requested.unwrap_or_else(detect_linux_device);
    match id {
        DeviceId::Rm1 => Ok(Box::new(rm1::Rm1Backend::open()?)),
        DeviceId::Rm2 => Ok(Box::new(rm1::Rm1Backend::open_with_profile(
            DeviceProfile::RM2,
        )?)),
        DeviceId::KindlePw3 => Ok(Box::new(kindle_pw3::KindlePw3Backend::open()?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_detection_from_hints_covers_rm1_rm2_and_kindle_pw3() {
        assert_eq!(
            detect_device_from_hints(Some("reMarkable 1.0"), None, false, Some((1404, 1872))),
            DeviceId::Rm1
        );
        assert_eq!(
            detect_device_from_hints(Some("reMarkable 2.0"), None, false, Some((1404, 1872))),
            DeviceId::Rm2
        );
        assert_eq!(
            detect_device_from_hints(None, Some("Kindle Pinot (Wario)"), true, Some((1072, 1448))),
            DeviceId::KindlePw3
        );
        assert_eq!(
            detect_device_from_hints(None, Some("Freescale i.MX6 SoloLite"), true, None),
            DeviceId::KindlePw3
        );
        assert_eq!(
            detect_device_from_hints(None, None, false, Some((1072, 1448))),
            DeviceId::KindlePw3
        );
    }
}

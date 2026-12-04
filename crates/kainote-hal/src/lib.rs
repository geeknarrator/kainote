pub mod canvas;
pub mod font;
pub mod headless;
pub mod icons;

#[cfg(feature = "sim")]
pub mod sim;

#[cfg(target_os = "linux")]
pub mod rm1;

use anyhow::Result;
use kainote_protocol::Rect;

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
    /// All fingers lifted after a pinch or pan gesture (triggers crisp grayscale settle).
    TouchGestureEnd,
    ButtonPress(PhysicalButton),
    /// Simulator keyboard shortcut to switch tools (0=Pen, 1=Highlighter, 2=Eraser).
    QuickTool(u8),
    /// Simulator keyboard shortcut to force full refresh.
    ForceRefresh,
    Quit,
}

/// Platform backend implemented by both Mac Simulator (`sim`) and reMarkable 1 (`rm1`).
pub trait PlatformBackend {
    /// Push a dirty region of the grayscale canvas to the physical or simulated display.
    fn present(&mut self, canvas: &Canvas, region: Rect, mode: RefreshMode) -> Result<()>;

    /// Poll pending input events without blocking excessively.
    fn poll_events(&mut self, out: &mut Vec<InputEvent>) -> Result<()>;

    /// Block efficiently until an input event arrives or `timeout_ms` elapses.
    /// On rM1 Linux this uses kernel `poll()` on evdev fds (<0.2ms wakeup, 0% idle CPU).
    fn wait_for_events(&mut self, timeout_ms: i32) {
        if timeout_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(timeout_ms as u64));
        }
    }

    /// Optional battery percentage (0..=100).
    fn battery_percent(&self) -> Option<u8> {
        None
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

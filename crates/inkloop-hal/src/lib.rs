pub mod canvas;
pub mod font;
pub mod headless;
pub mod icons;

#[cfg(feature = "sim")]
pub mod sim;

#[cfg(target_os = "linux")]
pub mod rm1;

use anyhow::Result;
use inkloop_protocol::Rect;

pub use canvas::Canvas;
pub use font::{FontStyle, TextRenderer};

/// E-ink waveform refresh hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshMode {
    /// Fastest monochrome ink update (DU / A2 waveform on rM1, ~15-30ms).
    FastInk,
    /// High-quality 16-level grayscale update (GC16 / GLR16 on rM1).
    Crisp,
    /// Full anti-ghosting clear + grayscale redraw.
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
    PenDown { x: f32, y: f32, pressure: f32 },
    PenMove { x: f32, y: f32, pressure: f32 },
    PenUp,
    /// Simulator convenience: right-click drag acts as a quick eraser.
    AltEraserDown { x: f32, y: f32 },
    AltEraserMove { x: f32, y: f32 },
    AltEraserUp,
    TouchTap { x: u32, y: u32 },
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

    /// Optional battery percentage (0..=100).
    fn battery_percent(&self) -> Option<u8> {
        None
    }

    /// Whether the backend wants the main loop to sleep briefly when idle.
    fn is_open(&self) -> bool {
        true
    }
}

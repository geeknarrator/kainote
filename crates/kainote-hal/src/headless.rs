use anyhow::Result;
use kainote_protocol::Rect;

use crate::{Canvas, InputEvent, PlatformBackend, RefreshMode};

/// Headless backend for automated tests and scripted rendering.
#[derive(Default)]
pub struct HeadlessBackend {
    pub pending_events: Vec<InputEvent>,
    pub presents: Vec<(Rect, RefreshMode)>,
    pub open: bool,
}

impl HeadlessBackend {
    pub fn new(events: Vec<InputEvent>) -> Self {
        Self {
            pending_events: events,
            presents: Vec::new(),
            open: true,
        }
    }
}

impl PlatformBackend for HeadlessBackend {
    fn present(&mut self, _canvas: &Canvas, region: Rect, mode: RefreshMode) -> Result<()> {
        self.presents.push((region, mode));
        Ok(())
    }

    fn poll_events(&mut self, out: &mut Vec<InputEvent>) -> Result<()> {
        out.append(&mut self.pending_events);
        Ok(())
    }

    fn battery_percent(&self) -> Option<u8> {
        Some(100)
    }

    fn is_open(&self) -> bool {
        self.open
    }
}

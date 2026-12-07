use anyhow::Result;
use kainote_protocol::{DeviceProfile, Rect};

use crate::{Canvas, InputEvent, PlatformBackend, RefreshMode};

/// Headless backend for automated tests and scripted rendering.
#[derive(Default)]
pub struct HeadlessBackend {
    pub profile: DeviceProfile,
    pub touch_draw_mode: bool,
    pub frontlight: Option<u8>,
    pub pending_events: Vec<InputEvent>,
    pub presents: Vec<(Rect, RefreshMode)>,
    pub open: bool,
}

impl HeadlessBackend {
    pub fn new(events: Vec<InputEvent>) -> Self {
        Self {
            profile: DeviceProfile::RM1,
            touch_draw_mode: false,
            frontlight: None,
            pending_events: events,
            presents: Vec::new(),
            open: true,
        }
    }

    pub fn with_profile(profile: DeviceProfile) -> Self {
        Self {
            profile,
            touch_draw_mode: false,
            frontlight: profile.has_frontlight.then_some(40),
            pending_events: Vec::new(),
            presents: Vec::new(),
            open: true,
        }
    }
}

impl PlatformBackend for HeadlessBackend {
    fn profile(&self) -> DeviceProfile {
        self.profile
    }

    fn set_touch_draw_mode(&mut self, enabled: bool) {
        self.touch_draw_mode = enabled;
    }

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

    fn frontlight_percent(&self) -> Option<u8> {
        self.frontlight
    }

    fn set_frontlight_percent(&mut self, percent: u8) -> Result<()> {
        if self.profile.has_frontlight {
            self.frontlight = Some(percent.min(100));
        }
        Ok(())
    }

    fn is_open(&self) -> bool {
        self.open
    }
}

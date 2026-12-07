use std::time::Instant;

use crate::InputEvent;

pub const MAX_MT_SLOTS: usize = 5;

/// Coordinate transform from raw evdev `ABS_MT_POSITION_X/Y` into display pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TouchTransform {
    pub swap_xy: bool,
    pub invert_x: bool,
    pub invert_y: bool,
}

impl TouchTransform {
    pub const RM1: Self = Self {
        swap_xy: false,
        invert_x: true,
        invert_y: true,
    };

    pub const KINDLE_PW3: Self = Self {
        swap_xy: false,
        invert_x: false,
        invert_y: false,
    };

    pub fn from_env(default: Self) -> Self {
        fn flag(name: &str, def: bool) -> bool {
            match std::env::var(name).ok().as_deref().map(str::trim) {
                Some("1") | Some("true") | Some("TRUE") => true,
                Some("0") | Some("false") | Some("FALSE") => false,
                _ => def,
            }
        }
        Self {
            swap_xy: flag("KAINOTE_TOUCH_SWAP_XY", default.swap_xy),
            invert_x: flag("KAINOTE_TOUCH_INVERT_X", default.invert_x),
            invert_y: flag("KAINOTE_TOUCH_INVERT_Y", default.invert_y),
        }
    }

    #[inline]
    pub fn map_point(
        self,
        raw_x: i32,
        raw_y: i32,
        min_x: i32,
        max_x: i32,
        min_y: i32,
        max_y: i32,
        disp_w: u32,
        disp_h: u32,
    ) -> (f32, f32) {
        let span_x = (max_x - min_x).max(1) as f32;
        let span_y = (max_y - min_y).max(1) as f32;
        let mut nx = ((raw_x - min_x) as f32 / span_x).clamp(0.0, 1.0);
        let mut ny = ((raw_y - min_y) as f32 / span_y).clamp(0.0, 1.0);
        if self.swap_xy {
            std::mem::swap(&mut nx, &mut ny);
        }
        if self.invert_x {
            nx = 1.0 - nx;
        }
        if self.invert_y {
            ny = 1.0 - ny;
        }
        let max_px = disp_w.saturating_sub(1) as f32;
        let max_py = disp_h.saturating_sub(1) as f32;
        (
            (nx * max_px).clamp(0.0, max_px),
            (ny * max_py).clamp(0.0, max_py),
        )
    }
}

/// How single-finger and two-finger capacitive touch events are interpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchPolicy {
    /// rM1 mode: Wacom EMR draws; capacitive touch only emits taps and 2-finger pinch-zoom.
    StrictTapAndPinch,
    /// Non-EMR Read mode: 1-finger taps emit `TouchTap`, 1-finger drags emit `TouchPan`,
    /// 2-finger gestures emit `PinchZoom` + `TouchPan`.
    CapacitiveRead,
    /// Non-EMR Draw mode: 1-finger drags emit `PenDown`/`PenMove`/`PenUp` with EMA smoothing
    /// and velocity-based stroke width; 2-finger gestures stay pan/zoom.
    CapacitiveDraw,
}

/// Adaptive EMA coordinate smoother + velocity-to-pressure curve for capacitive drawing.
#[derive(Debug, Clone)]
pub struct CapacitiveDrawFilter {
    initialized: bool,
    smooth_x: f32,
    smooth_y: f32,
    smooth_pressure: f32,
    last_time: Option<Instant>,
}

impl Default for CapacitiveDrawFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl CapacitiveDrawFilter {
    pub fn new() -> Self {
        Self {
            initialized: false,
            smooth_x: 0.0,
            smooth_y: 0.0,
            smooth_pressure: 0.72,
            last_time: None,
        }
    }

    pub fn reset(&mut self) {
        self.initialized = false;
        self.smooth_pressure = 0.72;
        self.last_time = None;
    }

    pub fn down(&mut self, x: f32, y: f32, now: Instant) -> (f32, f32, f32) {
        self.initialized = true;
        self.smooth_x = x;
        self.smooth_y = y;
        self.smooth_pressure = 0.72;
        self.last_time = Some(now);
        (x, y, self.smooth_pressure)
    }

    pub fn sample(&mut self, x: f32, y: f32, now: Instant) -> (f32, f32, f32) {
        if !self.initialized {
            return self.down(x, y, now);
        }
        let dt_ms = self
            .last_time
            .map(|prev| {
                now.saturating_duration_since(prev)
                    .as_secs_f32()
                    .mul_add(1000.0, 0.0)
            })
            .unwrap_or(16.0)
            .clamp(1.0, 120.0);

        let raw_step = (x - self.smooth_x).hypot(y - self.smooth_y);
        // Adaptive EMA: smooth micro-jitter on slow curves, track closely on fast sweeps.
        let alpha = (0.48 + (raw_step - 3.0).clamp(0.0, 24.0) / 24.0 * 0.37).clamp(0.48, 0.85);
        let nx = alpha * x + (1.0 - alpha) * self.smooth_x;
        let ny = alpha * y + (1.0 - alpha) * self.smooth_y;

        let moved = (nx - self.smooth_x).hypot(ny - self.smooth_y);
        let speed_px_per_ms = moved / dt_ms;
        // Slower strokes -> heavier pressure (0.94); faster sweeps -> tapered pressure (0.36).
        let speed_norm = ((speed_px_per_ms - 0.15) / 2.05).clamp(0.0, 1.0);
        let target_pressure = 0.94 - speed_norm * (0.94 - 0.36);
        self.smooth_pressure =
            (0.35 * target_pressure + 0.65 * self.smooth_pressure).clamp(0.32, 0.96);

        self.smooth_x = nx;
        self.smooth_y = ny;
        self.last_time = Some(now);
        (nx, ny, self.smooth_pressure)
    }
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

/// Shared Linux MT Protocol B slot and gesture tracker.
pub struct MtSlotTracker {
    disp_w: u32,
    disp_h: u32,
    min_x: i32,
    max_x: i32,
    min_y: i32,
    max_y: i32,
    max_major: f32,
    transform: TouchTransform,
    policy: TouchPolicy,
    cur_slot: usize,
    slot_valid: bool,
    slots: [TouchSlot; MAX_MT_SLOTS],
    session_active: bool,
    suppressed_by_palm: bool,
    pinch_committed: bool,
    gesture_moved: bool,
    pan_emitted: bool,
    had_multi: bool,
    draw_active: bool,
    draw_started_at: Option<Instant>,
    draw_start_pos: (f32, f32),
    draw_max_travel_sq: f32,
    draw_filter: CapacitiveDrawFilter,
    single_start: Option<(f32, f32)>,
    single_last: Option<(f32, f32)>,
    multi_last_mid: Option<(f32, f32)>,
    init_pinch_dist: Option<f32>,
    prev_pinch_dist: Option<f32>,
}

impl MtSlotTracker {
    pub fn new(
        disp_w: u32,
        disp_h: u32,
        min_x: i32,
        max_x: i32,
        min_y: i32,
        max_y: i32,
        max_major: f32,
        transform: TouchTransform,
        policy: TouchPolicy,
    ) -> Self {
        Self {
            disp_w,
            disp_h,
            min_x,
            max_x: max_x.max(min_x + 1),
            min_y,
            max_y: max_y.max(min_y + 1),
            max_major,
            transform,
            policy,
            cur_slot: 0,
            slot_valid: true,
            slots: [TouchSlot::default(); MAX_MT_SLOTS],
            session_active: false,
            suppressed_by_palm: false,
            pinch_committed: false,
            gesture_moved: false,
            pan_emitted: false,
            had_multi: false,
            draw_active: false,
            draw_started_at: None,
            draw_start_pos: (0.0, 0.0),
            draw_max_travel_sq: 0.0,
            draw_filter: CapacitiveDrawFilter::new(),
            single_start: None,
            single_last: None,
            multi_last_mid: None,
            init_pinch_dist: None,
            prev_pinch_dist: None,
        }
    }

    pub fn policy(&self) -> TouchPolicy {
        self.policy
    }

    pub fn set_policy(&mut self, policy: TouchPolicy) {
        if self.policy != policy {
            self.policy = policy;
            if self.session_active {
                // Prevent mid-contact mode flips (e.g. tapping the Read/Draw toggle)
                // from emitting a follow-up TouchTap or stray ink on finger lift.
                self.suppressed_by_palm = true;
                self.draw_active = false;
                self.draw_filter.reset();
            }
        }
    }

    pub fn suppress_current_session(&mut self) {
        self.suppressed_by_palm = true;
    }

    pub fn reset_all(&mut self) {
        self.cur_slot = 0;
        self.slot_valid = true;
        self.slots = [TouchSlot::default(); MAX_MT_SLOTS];
        self.reset_session();
    }

    fn reset_session(&mut self) {
        self.session_active = false;
        self.suppressed_by_palm = false;
        self.pinch_committed = false;
        self.gesture_moved = false;
        self.pan_emitted = false;
        self.had_multi = false;
        self.draw_active = false;
        self.draw_started_at = None;
        self.draw_max_travel_sq = 0.0;
        self.draw_filter.reset();
        self.single_start = None;
        self.single_last = None;
        self.multi_last_mid = None;
        self.init_pinch_dist = None;
        self.prev_pinch_dist = None;
    }

    pub fn on_slot(&mut self, slot: i32) {
        if slot >= 0 && (slot as usize) < MAX_MT_SLOTS {
            self.cur_slot = slot as usize;
            self.slot_valid = true;
        } else {
            self.slot_valid = false;
        }
    }

    pub fn on_tracking_id(&mut self, id: i32) {
        if !self.slot_valid {
            return;
        }
        let now_active = id >= 0;
        self.slots[self.cur_slot].active = now_active;
        if !now_active {
            self.slots[self.cur_slot].initialized = false;
            self.slots[self.cur_slot].touch_major = 0;
        }
    }

    pub fn on_touch_major(&mut self, major: i32) {
        if self.slot_valid {
            self.slots[self.cur_slot].touch_major = major;
        }
    }

    pub fn on_pos_x(&mut self, raw_x: i32) {
        if self.slot_valid {
            self.slots[self.cur_slot].raw_x = raw_x;
        }
    }

    pub fn on_pos_y(&mut self, raw_y: i32) {
        if self.slot_valid {
            self.slots[self.cur_slot].raw_y = raw_y;
        }
    }

    pub fn on_syn_dropped(&mut self, out: &mut Vec<InputEvent>) {
        if self.draw_active {
            out.push(InputEvent::PenCancel);
        }
        self.reset_all();
    }

    fn draw_can_cancel(&self, now: Instant) -> bool {
        let recent = self
            .draw_started_at
            .is_some_and(|t| now.saturating_duration_since(t).as_millis() < 160);
        recent && self.draw_max_travel_sq < 32.0 * 32.0
    }

    pub fn on_syn_report(&mut self, now: Instant, palm_locked: bool, out: &mut Vec<InputEvent>) {
        let mut raw_pts = [(0.0f32, 0.0f32); 2];
        let mut smooth_pts = [(0.0f32, 0.0f32); 2];
        let mut active_count = 0usize;
        let mut palm_blob = false;
        let palm_major_thresh = if self.max_major >= 20.0 {
            (self.max_major * 0.36) as i32
        } else {
            i32::MAX
        };

        for s in &mut self.slots {
            if s.active {
                if s.touch_major >= palm_major_thresh {
                    palm_blob = true;
                }
                let (rx, ry) = self.transform.map_point(
                    s.raw_x,
                    s.raw_y,
                    self.min_x,
                    self.max_x,
                    self.min_y,
                    self.max_y,
                    self.disp_w,
                    self.disp_h,
                );
                if !s.initialized {
                    s.smooth_x = rx;
                    s.smooth_y = ry;
                    s.initialized = true;
                } else {
                    s.smooth_x = 0.80 * rx + 0.20 * s.smooth_x;
                    s.smooth_y = 0.80 * ry + 0.20 * s.smooth_y;
                }
                if active_count < 2 {
                    raw_pts[active_count] = (rx, ry);
                    smooth_pts[active_count] = (s.smooth_x, s.smooth_y);
                }
                active_count += 1;
            }
        }

        if palm_locked || palm_blob || active_count >= 3 {
            self.suppressed_by_palm = true;
            if self.draw_active {
                out.push(if self.draw_can_cancel(now) {
                    InputEvent::PenCancel
                } else {
                    InputEvent::PenUp
                });
                self.draw_active = false;
            }
        }

        if active_count == 2 {
            if self.draw_active {
                out.push(if self.draw_can_cancel(now) {
                    InputEvent::PenCancel
                } else {
                    InputEvent::PenUp
                });
                self.draw_active = false;
            }
            self.session_active = true;
            self.had_multi = true;
            self.single_last = None;

            if !self.suppressed_by_palm {
                let (x0, y0) = smooth_pts[0];
                let (x1, y1) = smooth_pts[1];
                let mx = 0.5 * (x0 + x1);
                let my = 0.5 * (y0 + y1);
                let dist = (x1 - x0).hypot(y1 - y0);

                if (50.0..=1300.0).contains(&dist) {
                    let init_d = *self.init_pinch_dist.get_or_insert(dist);
                    let prev_d = *self.prev_pinch_dist.get_or_insert(dist);
                    if !self.pinch_committed
                        && init_d > 40.0
                        && (dist / init_d - 1.0).abs() >= 0.055
                    {
                        self.pinch_committed = true;
                    }
                    if self.pinch_committed && prev_d > 40.0 {
                        let ratio = dist / prev_d;
                        if (ratio - 1.0).abs() >= 0.012 {
                            out.push(InputEvent::PinchZoom {
                                scale_ratio: ratio,
                                center_x: mx,
                                center_y: my,
                            });
                            self.prev_pinch_dist = Some(dist);
                            self.gesture_moved = true;
                        }
                    }
                }

                if self.policy != TouchPolicy::StrictTapAndPinch {
                    if let Some((pmx, pmy)) = self.multi_last_mid {
                        let dx = mx - pmx;
                        let dy = my - pmy;
                        if dx * dx + dy * dy >= 9.0 {
                            out.push(InputEvent::TouchPan { dx, dy });
                            self.multi_last_mid = Some((mx, my));
                            self.pan_emitted = true;
                            self.gesture_moved = true;
                        }
                    } else {
                        self.multi_last_mid = Some((mx, my));
                    }
                }
            }
        } else if active_count == 1 {
            self.session_active = true;
            self.prev_pinch_dist = None;
            self.multi_last_mid = None;
            let (rx, ry) = raw_pts[0];
            let (x, y) = smooth_pts[0];

            if !self.had_multi && !self.suppressed_by_palm {
                match self.policy {
                    TouchPolicy::CapacitiveDraw => {
                        if !self.draw_active {
                            let (sx, sy, pressure) = self.draw_filter.down(rx, ry, now);
                            self.draw_active = true;
                            self.draw_started_at = Some(now);
                            self.draw_start_pos = (sx, sy);
                            self.draw_max_travel_sq = 0.0;
                            out.push(InputEvent::PenDown {
                                x: sx,
                                y: sy,
                                pressure,
                            });
                        } else {
                            let (sx, sy, pressure) = self.draw_filter.sample(rx, ry, now);
                            let dx = sx - self.draw_start_pos.0;
                            let dy = sy - self.draw_start_pos.1;
                            self.draw_max_travel_sq =
                                self.draw_max_travel_sq.max(dx * dx + dy * dy);
                            out.push(InputEvent::PenMove {
                                x: sx,
                                y: sy,
                                pressure,
                            });
                        }
                    }
                    TouchPolicy::CapacitiveRead => {
                        if let Some((sx0, sy0)) = self.single_start {
                            let dx0 = x - sx0;
                            let dy0 = y - sy0;
                            if !self.gesture_moved && dx0 * dx0 + dy0 * dy0 >= 24.0 * 24.0 {
                                self.gesture_moved = true;
                            }
                            if self.gesture_moved {
                                if let Some((lx, ly)) = self.single_last {
                                    let dx = x - lx;
                                    let dy = y - ly;
                                    if dx * dx + dy * dy >= 4.0 {
                                        out.push(InputEvent::TouchPan { dx, dy });
                                        self.pan_emitted = true;
                                        self.single_last = Some((x, y));
                                    }
                                }
                            } else {
                                self.single_last = Some((x, y));
                            }
                        } else {
                            self.single_start = Some((x, y));
                            self.single_last = Some((x, y));
                        }
                    }
                    TouchPolicy::StrictTapAndPinch => {
                        if let Some((sx0, sy0)) = self.single_start {
                            let dx0 = x - sx0;
                            let dy0 = y - sy0;
                            if dx0 * dx0 + dy0 * dy0 >= 32.0 * 32.0 {
                                self.gesture_moved = true;
                            }
                            self.single_last = Some((x, y));
                        } else {
                            self.single_start = Some((x, y));
                            self.single_last = Some((x, y));
                        }
                    }
                }
            }
        } else if self.session_active {
            if self.draw_active {
                out.push(InputEvent::PenUp);
                self.draw_active = false;
            } else if !self.suppressed_by_palm && !self.gesture_moved && !self.had_multi {
                if let Some((lx, ly)) = self.single_last {
                    out.push(InputEvent::TouchTap {
                        x: lx.round() as u32,
                        y: ly.round() as u32,
                    });
                }
            } else if !self.suppressed_by_palm && (self.pinch_committed || self.pan_emitted) {
                out.push(InputEvent::TouchGestureEnd);
            }
            self.reset_session();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn capacitive_draw_filter_smooths_and_varies_pressure_by_velocity() {
        let mut f = CapacitiveDrawFilter::new();
        let t0 = Instant::now();
        let (x0, y0, p0) = f.down(100.0, 100.0, t0);
        assert_eq!((x0, y0), (100.0, 100.0));
        assert!((p0 - 0.72).abs() < 0.01);

        // Very slow deliberate strokes build up higher pressure (thicker ink).
        let mut slow_p = p0;
        for i in 1..=6 {
            let (_, _, p) = f.sample(
                100.0 + i as f32 * 1.5,
                100.0,
                t0 + Duration::from_millis(i * 20),
            );
            slow_p = p;
        }
        assert!(
            slow_p > 0.80,
            "slow stroke pressure should rise, got {slow_p}"
        );

        // Fast sweeping stroke tapers pressure down smoothly.
        let mut fast_p = slow_p;
        for i in 1..=6 {
            let (_, _, p) = f.sample(
                110.0 + i as f32 * 40.0,
                100.0,
                t0 + Duration::from_millis(120 + i * 10),
            );
            fast_p = p;
        }
        assert!(
            fast_p < slow_p - 0.15,
            "fast stroke pressure ({fast_p}) should taper below slow ({slow_p})"
        );
    }

    #[test]
    fn mt_tracker_read_mode_taps_and_pans_while_draw_mode_draws_and_cancels_on_pinch() {
        let t0 = Instant::now();
        let mut tracker = MtSlotTracker::new(
            1072,
            1448,
            0,
            1071,
            0,
            1447,
            0.0,
            TouchTransform::KINDLE_PW3,
            TouchPolicy::CapacitiveRead,
        );
        let mut out = Vec::new();

        // 1. Read mode: short tap -> TouchTap
        tracker.on_slot(0);
        tracker.on_tracking_id(1);
        tracker.on_pos_x(200);
        tracker.on_pos_y(300);
        tracker.on_syn_report(t0, false, &mut out);
        tracker.on_tracking_id(-1);
        tracker.on_syn_report(t0 + Duration::from_millis(30), false, &mut out);
        assert_eq!(out, vec![InputEvent::TouchTap { x: 200, y: 300 }]);

        // 2. Read mode: horizontal drag -> TouchPan + TouchGestureEnd
        out.clear();
        tracker.on_tracking_id(2);
        tracker.on_pos_x(500);
        tracker.on_pos_y(600);
        tracker.on_syn_report(t0 + Duration::from_millis(100), false, &mut out);
        tracker.on_pos_x(400);
        tracker.on_syn_report(t0 + Duration::from_millis(120), false, &mut out);
        tracker.on_tracking_id(-1);
        tracker.on_syn_report(t0 + Duration::from_millis(140), false, &mut out);
        assert!(out.iter().any(|e| matches!(e, InputEvent::TouchPan { .. })));
        assert_eq!(out.last(), Some(&InputEvent::TouchGestureEnd));

        // 3. Draw mode: 1-finger drag emits PenDown / PenMove / PenUp
        out.clear();
        tracker.set_policy(TouchPolicy::CapacitiveDraw);
        tracker.on_tracking_id(3);
        tracker.on_pos_x(300);
        tracker.on_pos_y(400);
        tracker.on_syn_report(t0 + Duration::from_millis(200), false, &mut out);
        tracker.on_pos_x(340);
        tracker.on_pos_y(420);
        tracker.on_syn_report(t0 + Duration::from_millis(215), false, &mut out);
        tracker.on_tracking_id(-1);
        tracker.on_syn_report(t0 + Duration::from_millis(230), false, &mut out);
        assert!(matches!(out[0], InputEvent::PenDown { .. }));
        assert!(matches!(out[1], InputEvent::PenMove { .. }));
        assert_eq!(out[2], InputEvent::PenUp);

        // 4. Draw mode: 2nd finger lands quickly -> PenCancel + PinchZoom + TouchGestureEnd
        out.clear();
        let t_pinch = t0 + Duration::from_millis(300);
        tracker.on_slot(0);
        tracker.on_tracking_id(4);
        tracker.on_pos_x(400);
        tracker.on_pos_y(600);
        tracker.on_syn_report(t_pinch, false, &mut out);
        assert!(matches!(out[0], InputEvent::PenDown { .. }));

        tracker.on_slot(1);
        tracker.on_tracking_id(5);
        tracker.on_pos_x(600);
        tracker.on_pos_y(600);
        tracker.on_syn_report(t_pinch + Duration::from_millis(20), false, &mut out);
        assert_eq!(out[1], InputEvent::PenCancel);

        // Spread fingers apart -> PinchZoom
        tracker.on_slot(0);
        tracker.on_pos_x(300);
        tracker.on_slot(1);
        tracker.on_pos_x(700);
        tracker.on_syn_report(t_pinch + Duration::from_millis(40), false, &mut out);
        assert!(out
            .iter()
            .any(|e| matches!(e, InputEvent::PinchZoom { scale_ratio, .. } if *scale_ratio > 1.0)));

        // Lift both fingers -> TouchGestureEnd (and NO extra PenDown if one lifts slightly earlier!)
        tracker.on_slot(0);
        tracker.on_tracking_id(-1);
        tracker.on_syn_report(t_pinch + Duration::from_millis(60), false, &mut out);
        tracker.on_slot(1);
        tracker.on_tracking_id(-1);
        tracker.on_syn_report(t_pinch + Duration::from_millis(80), false, &mut out);
        assert!(!out[2..]
            .iter()
            .any(|e| matches!(e, InputEvent::PenDown { .. })));
        assert_eq!(out.last(), Some(&InputEvent::TouchGestureEnd));
    }
}

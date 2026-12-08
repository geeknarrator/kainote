//! Watches raw multi-touch (protocol B) events without taking the touchscreen, so the stock
//! Kindle reader keeps working, and reports when a touch ends. A short tap with two fingers
//! (by default) opens the overlay; any other touch may have turned the page.

use std::time::{Duration, Instant};

pub const EV_SYN: u16 = 0x00;
pub const EV_ABS: u16 = 0x03;
pub const SYN_REPORT: u16 = 0;
pub const SYN_DROPPED: u16 = 3;
pub const ABS_MT_SLOT: u16 = 0x2f;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;

const MAX_SLOTS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchEnd {
    /// All fingers lifted after a short, still tap with at least the configured finger count.
    MultiFingerTap { fingers: usize },
    /// Any other touch (page turn, menu tap, swipe, long press).
    Other { fingers: usize },
}

#[derive(Debug, Clone, Copy, Default)]
struct Slot {
    active: bool,
    pos: (i32, i32),
    start: Option<(i32, i32)>,
}

#[derive(Debug, Clone, Copy)]
struct Session {
    started: Instant,
    max_fingers: usize,
    max_travel_sq: i64,
}

pub struct TapDetector {
    fingers: usize,
    max_duration: Duration,
    max_travel_sq: i64,
    cur: usize,
    slots: [Slot; MAX_SLOTS],
    session: Option<Session>,
    dropped: bool,
}

impl TapDetector {
    /// `axis_span` is the larger raw coordinate range of the touchscreen; a tap may move at
    /// most 6% of it.
    pub fn new(fingers: usize, axis_span: i32) -> Self {
        let travel = (axis_span.max(100) as i64) * 6 / 100;
        Self {
            fingers: fingers.clamp(2, 5),
            max_duration: Duration::from_millis(900),
            max_travel_sq: travel * travel,
            cur: 0,
            slots: [Slot::default(); MAX_SLOTS],
            session: None,
            dropped: false,
        }
    }

    pub fn reset(&mut self) {
        self.cur = 0;
        self.slots = [Slot::default(); MAX_SLOTS];
        self.session = None;
        self.dropped = false;
    }

    /// Feeds one kernel input event. Returns what happened when the last finger lifts.
    pub fn feed(&mut self, type_: u16, code: u16, value: i32, now: Instant) -> Option<TouchEnd> {
        match (type_, code) {
            (EV_ABS, ABS_MT_SLOT) => {
                self.cur = usize::try_from(value).unwrap_or(0).min(MAX_SLOTS - 1);
            }
            (EV_ABS, ABS_MT_TRACKING_ID) => {
                let s = &mut self.slots[self.cur];
                if value < 0 {
                    s.active = false;
                } else {
                    s.active = true;
                    s.start = None;
                }
            }
            (EV_ABS, ABS_MT_POSITION_X) => self.slots[self.cur].pos.0 = value,
            (EV_ABS, ABS_MT_POSITION_Y) => self.slots[self.cur].pos.1 = value,
            (EV_SYN, SYN_DROPPED) => self.dropped = true,
            (EV_SYN, SYN_REPORT) => return self.on_report(now),
            _ => {}
        }
        None
    }

    fn on_report(&mut self, now: Instant) -> Option<TouchEnd> {
        let mut active = 0usize;
        let mut travel = 0i64;
        for s in &mut self.slots {
            if !s.active {
                continue;
            }
            active += 1;
            let start = *s.start.get_or_insert(s.pos);
            let dx = (s.pos.0 - start.0) as i64;
            let dy = (s.pos.1 - start.1) as i64;
            travel = travel.max(dx * dx + dy * dy);
        }

        if active > 0 {
            let session = self.session.get_or_insert(Session {
                started: now,
                max_fingers: 0,
                max_travel_sq: 0,
            });
            session.max_fingers = session.max_fingers.max(active);
            session.max_travel_sq = session.max_travel_sq.max(travel);
            return None;
        }

        let session = self.session.take()?;
        let dropped = std::mem::take(&mut self.dropped);
        let is_tap = !dropped
            && session.max_fingers >= self.fingers
            && now.saturating_duration_since(session.started) <= self.max_duration
            && session.max_travel_sq <= self.max_travel_sq;
        Some(if is_tap {
            TouchEnd::MultiFingerTap {
                fingers: session.max_fingers,
            }
        } else {
            TouchEnd::Other {
                fingers: session.max_fingers,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Feed {
        det: TapDetector,
        t: Instant,
        out: Vec<TouchEnd>,
    }

    impl Feed {
        fn new() -> Self {
            Self {
                det: TapDetector::new(3, 1448),
                t: Instant::now(),
                out: Vec::new(),
            }
        }
        fn ev(&mut self, type_: u16, code: u16, value: i32) {
            if let Some(e) = self.det.feed(type_, code, value, self.t) {
                self.out.push(e);
            }
        }
        fn down(&mut self, slot: i32, id: i32, x: i32, y: i32) {
            self.ev(EV_ABS, ABS_MT_SLOT, slot);
            self.ev(EV_ABS, ABS_MT_TRACKING_ID, id);
            self.ev(EV_ABS, ABS_MT_POSITION_X, x);
            self.ev(EV_ABS, ABS_MT_POSITION_Y, y);
        }
        fn up(&mut self, slot: i32) {
            self.ev(EV_ABS, ABS_MT_SLOT, slot);
            self.ev(EV_ABS, ABS_MT_TRACKING_ID, -1);
        }
        fn sync(&mut self) {
            self.ev(EV_SYN, SYN_REPORT, 0);
        }
        fn wait(&mut self, ms: u64) {
            self.t += Duration::from_millis(ms);
        }
    }

    #[test]
    fn three_finger_tap_is_reported() {
        let mut f = Feed::new();
        f.down(0, 1, 300, 600);
        f.sync();
        f.down(1, 2, 500, 620);
        f.down(2, 3, 700, 640);
        f.sync();
        f.wait(180);
        f.up(0);
        f.up(1);
        f.sync();
        f.up(2);
        f.sync();
        assert_eq!(f.out, vec![TouchEnd::MultiFingerTap { fingers: 3 }]);
    }

    #[test]
    fn page_turn_tap_and_swipes_are_other() {
        let mut f = Feed::new();
        f.down(0, 1, 1000, 700);
        f.sync();
        f.wait(90);
        f.up(0);
        f.sync();
        // Three fingers that slide (a swipe) are not a tap.
        f.down(0, 2, 300, 600);
        f.down(1, 3, 500, 600);
        f.down(2, 4, 700, 600);
        f.sync();
        f.ev(EV_ABS, ABS_MT_SLOT, 0);
        f.ev(EV_ABS, ABS_MT_POSITION_Y, 900);
        f.sync();
        f.up(0);
        f.up(1);
        f.up(2);
        f.sync();
        assert_eq!(
            f.out,
            vec![
                TouchEnd::Other { fingers: 1 },
                TouchEnd::Other { fingers: 3 }
            ]
        );
    }

    #[test]
    fn slow_three_finger_hold_is_other() {
        let mut f = Feed::new();
        f.down(0, 1, 300, 600);
        f.down(1, 2, 500, 600);
        f.down(2, 3, 700, 600);
        f.sync();
        f.wait(1500);
        f.up(0);
        f.up(1);
        f.up(2);
        f.sync();
        assert_eq!(f.out, vec![TouchEnd::Other { fingers: 3 }]);
    }

    #[test]
    fn position_kept_from_earlier_contact_in_same_slot() {
        // Protocol B only sends changed axes; a new contact at the same x/y sends none.
        let mut f = Feed::new();
        f.down(0, 1, 300, 600);
        f.sync();
        f.up(0);
        f.sync();
        f.ev(EV_ABS, ABS_MT_SLOT, 0);
        f.ev(EV_ABS, ABS_MT_TRACKING_ID, 5);
        f.down(1, 6, 500, 600);
        f.down(2, 7, 700, 600);
        f.sync();
        f.up(0);
        f.up(1);
        f.up(2);
        f.sync();
        assert_eq!(
            f.out,
            vec![
                TouchEnd::Other { fingers: 1 },
                TouchEnd::MultiFingerTap { fingers: 3 }
            ]
        );
    }
}

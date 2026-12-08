//! The overlay's background loop on a Kindle Paperwhite 3.
//!
//! The stock Kindle UI keeps running and keeps the screen and the touchscreen. This loop only
//! listens (without taking the touchscreen) and:
//! - after any touch ends, or the Kindle wakes, looks at the screen a few times; when it shows
//!   a page you wrote on before, it draws that ink over it;
//! - on a two-finger tap, pauses the Kindle UI, takes the touchscreen, and opens the writing
//!   session over the page. Done (or the power button, or 3 idle minutes) saves the ink, gives
//!   the touchscreen back and resumes the Kindle UI. The ink stays on screen until the reader
//!   draws over it;
//! - when the session's Kainote button is tapped, runs the full-screen Kainote app (this same
//!   binary) while the Kindle UI stays paused, and goes back to the book when it exits.

use std::fs::File;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use kainote_hal::kindle_pw3::KindlePw3Backend;
use kainote_hal::linux_evdev::{
    drain_evdev_fd, poll_fds, query_abs_bounds, read_input_events, scan_input_devices,
    KernelInputEvent, ABS_MT_POSITION_X, ABS_MT_POSITION_Y, EV_KEY, KEY_POWER,
};
use kainote_hal::{Canvas, FontStyle, PlatformBackend, RefreshMode, TextRenderer};
use kainote_protocol::Rect;

use super::cards;
use super::gesture::{TapDetector, TouchEnd};
use super::pagesig::{PageSig, BOTTOM_SKIP, TOP_SKIP};
use super::session::{Annotator, Asker, ExitReason};
use super::store::PageStore;

/// Log line with the wall-clock time, so the log shows when things happened.
macro_rules! olog {
    ($($arg:tt)*) => {
        log_line(&format!(
            "{} [overlay] {}",
            chrono::Local::now().format("%H:%M:%S"),
            format_args!($($arg)*)
        ))
    };
}

/// Writes a line to stderr and appends it to `KAINOTE_OVERLAY_LOG`, opening the file only
/// for the write: an open file on /mnt/us would stop the Kindle entering USB Drive Mode.
fn log_line(line: &str) {
    use std::io::Write;
    eprintln!("{line}");
    if let Some(path) = std::env::var_os("KAINOTE_OVERLAY_LOG").filter(|p| !p.is_empty()) {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// The signal that asked the overlay to stop (0 while running).
static STOP_SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_stop_signal(sig: libc::c_int) {
    STOP_SIGNAL.store(sig, Ordering::Relaxed);
}

fn stop_requested() -> bool {
    STOP_SIGNAL.load(Ordering::Relaxed) != 0
}

fn install_signal_handlers() {
    let handler = on_stop_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGUSR1, handler);
        // Started from a Library tap whose session may end; keep running.
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

fn signal_name(sig: i32) -> &'static str {
    match sig {
        libc::SIGUSR1 => "the Library switch (turned off)",
        libc::SIGTERM => "SIGTERM (the system, e.g. USB Drive Mode)",
        libc::SIGINT => "SIGINT",
        _ => "signal",
    }
}

/// Kindle UI processes paused while you write, in the order they are paused (resumed in
/// reverse). The same set the full-screen Kainote launcher pauses.
const UI_PROCESSES: [&str; 6] = ["cvm", "mesquite", "pillowd", "awesome", "Xorg", "X"];
/// Looks at the screen this long after a touch ends (a page turn takes ~0.3-1 s to draw).
const CHECK_AFTER_TOUCH_MS: [u64; 3] = [450, 1100, 2400];
/// And this long after the power button (waking up redraws the page).
const CHECK_AFTER_POWER_MS: [u64; 3] = [1500, 3000, 5000];
/// The writing session closes itself after this long without input.
const IDLE: Duration = Duration::from_secs(180);

static PAUSED: Mutex<Vec<i32>> = Mutex::new(Vec::new());

fn pids_named(name: &str) -> Vec<i32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let me = std::process::id() as i32;
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|&pid| pid != me)
        .filter(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim() == name)
        })
        .collect()
}

fn pause_kindle_ui() {
    let mut paused = PAUSED.lock().unwrap_or_else(|e| e.into_inner());
    for name in UI_PROCESSES {
        for pid in pids_named(name) {
            if unsafe { libc::kill(pid, libc::SIGSTOP) } == 0 {
                paused.push(pid);
            }
        }
    }
    olog!("paused {} Kindle UI processes", paused.len());
}

/// Resumes everything `pause_kindle_ui` paused. Safe to call more than once, and from the
/// panic hook.
pub fn resume_kindle_ui() {
    let mut paused = PAUSED.lock().unwrap_or_else(|e| e.into_inner());
    for &pid in paused.iter().rev() {
        unsafe {
            libc::kill(pid, libc::SIGCONT);
        }
    }
    paused.clear();
}

fn lipc_set(service: &str, prop: &str, value: &str) {
    let _ = Command::new("lipc-set-prop")
        .args([service, prop, value])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Non-grabbing handles on the touchscreen and power button.
struct Listener {
    touch: Option<File>,
    buttons: Option<File>,
    detector: TapDetector,
    buf: Vec<KernelInputEvent>,
}

impl Listener {
    fn open(fingers: usize) -> Self {
        let mut touch = None;
        let mut buttons = None;
        let mut span = 1448;
        for dev in scan_input_devices() {
            if (dev.lower.contains("cyttsp") || dev.lower.contains("touch")) && touch.is_none() {
                let (x0, x1) = query_abs_bounds(&dev.file, ABS_MT_POSITION_X, 0, 1071);
                let (y0, y1) = query_abs_bounds(&dev.file, ABS_MT_POSITION_Y, 0, 1447);
                span = (x1 - x0).max(y1 - y0);
                olog!("listening to touch {} ({})", dev.dev_path, dev.name);
                touch = Some(dev.file);
            } else if (dev.lower.contains("onkey")
                || dev.lower.contains("pwrkey")
                || dev.lower.contains("power"))
                && buttons.is_none()
            {
                olog!("listening to buttons {} ({})", dev.dev_path, dev.name);
                buttons = Some(dev.file);
            }
        }
        Self {
            touch,
            buttons,
            detector: TapDetector::new(fingers, span),
            buf: Vec::with_capacity(128),
        }
    }

    fn fds(&self) -> Vec<i32> {
        [&self.touch, &self.buttons]
            .into_iter()
            .flatten()
            .map(|f| f.as_raw_fd())
            .collect()
    }

    fn touch_ends(&mut self, now: Instant) -> Vec<TouchEnd> {
        let mut ends = Vec::new();
        let Some(t) = &mut self.touch else {
            return ends;
        };
        self.buf.clear();
        read_input_events(t, &mut self.buf);
        for ev in &self.buf {
            if let Some(end) = self.detector.feed(ev.type_, ev.code, ev.value, now) {
                ends.push(end);
            }
        }
        ends
    }

    fn power_pressed(&mut self) -> bool {
        let Some(b) = &mut self.buttons else {
            return false;
        };
        self.buf.clear();
        read_input_events(b, &mut self.buf);
        self.buf
            .iter()
            .any(|e| e.type_ == EV_KEY && e.code == KEY_POWER && e.value == 1)
    }

    fn drain(&mut self) {
        for f in [&self.touch, &self.buttons].into_iter().flatten() {
            drain_evdev_fd(f.as_raw_fd());
        }
        self.detector.reset();
    }
}

struct Overlay {
    backend: KindlePw3Backend,
    canvas: Canvas,
    store: PageStore,
    listener: Listener,
    /// Hash of the screen right after the overlay last drew on it, so the same screen is not
    /// redrawn again and again.
    shown: Option<u64>,
    capture_failed: bool,
    text: Rc<TextRenderer>,
    asker: Option<Asker>,
}

pub fn run_overlay_daemon(root: &Path, fingers: usize, asker: Option<Asker>) -> Result<()> {
    install_signal_handlers();
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        resume_kindle_ui();
        prev_hook(info);
    }));

    let mut backend = KindlePw3Backend::open_shared().context("open Kindle screen")?;
    backend.set_touch_draw_mode(true);
    let profile = backend.profile();
    let store = PageStore::open(root)?;
    olog!(
        "{} annotated pages in {}; tap with {fingers} fingers to write",
        store.len(),
        root.display()
    );
    let mut ov = Overlay {
        backend,
        canvas: Canvas::new(profile.width, profile.height),
        store,
        listener: Listener::open(fingers),
        shown: None,
        capture_failed: false,
        text: Rc::new(TextRenderer::load_system()),
        asker,
    };
    if ov.listener.touch.is_none() {
        anyhow::bail!("no touchscreen found");
    }
    // Set by kainote-overlay.sh: "boot" when the Kindle starts it (stay quiet), "install" the
    // first time.
    let start = std::env::var("KAINOTE_OVERLAY_START").unwrap_or_default();
    let hello = match start.as_str() {
        "boot" => None,
        "install" => Some(format!(
            "Kainote is ready  ·  tap a page with {fingers} fingers to write"
        )),
        _ => Some(format!(
            "Kainote overlay ON  ·  tap a page with {fingers} fingers to write"
        )),
    };
    if let Some(hello) = hello {
        ov.banner(&hello, Duration::from_millis(3500));
    }
    ov.listener.drain();

    let mut checks: Vec<Instant> = vec![Instant::now() + Duration::from_millis(800)];
    while !stop_requested() {
        let now = Instant::now();
        let timeout = checks
            .iter()
            .min()
            .map(|t| t.saturating_duration_since(now).as_millis() as i32)
            .unwrap_or(30_000)
            .clamp(0, 30_000);
        poll_fds(&ov.listener.fds(), timeout);

        let now = Instant::now();
        let ends = ov.listener.touch_ends(now);
        for e in &ends {
            olog!("touch ended: {e:?}");
        }
        if ends
            .iter()
            .any(|e| matches!(e, TouchEnd::MultiFingerTap { .. }))
        {
            checks.clear();
            if ov.annotate() {
                // Back from the Kainote app: the reader is repainting the page.
                schedule(&mut checks, Instant::now(), &CHECK_AFTER_POWER_MS);
            }
            continue;
        }
        if !ends.is_empty() {
            schedule(&mut checks, now, &CHECK_AFTER_TOUCH_MS);
        }
        if ov.listener.power_pressed() {
            schedule(&mut checks, now, &CHECK_AFTER_POWER_MS);
        }
        if checks.iter().any(|t| *t <= now) {
            checks.retain(|t| *t > now);
            ov.check_page();
        }
    }
    resume_kindle_ui();
    let sig = STOP_SIGNAL.load(Ordering::Relaxed);
    olog!("stopped by {}", signal_name(sig));
    if sig == libc::SIGUSR1 {
        ov.banner("Kainote overlay OFF", Duration::from_millis(2000));
    }
    Ok(())
}

/// Runs the full-screen Kainote app (this binary without `--overlay`) and waits for it to
/// exit (its EXIT > button). It takes the screen and touchscreen itself. Logs to
/// `$HOME/kainote.log`, like the Kainote.sh launcher.
fn run_kainote_app() {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "/mnt/us/kainote".into());
    for dir in ["cache", "journal", "fonts"] {
        let _ = std::fs::create_dir_all(home.join(dir));
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            olog!("cannot find the Kainote app: {e}");
            return;
        }
    };
    lipc_set("com.lab126.wifid", "cmState", "CONNECTED");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("kainote.log"));
    let (out, err) = match log.and_then(|f| Ok((f.try_clone()?, f))) {
        Ok((a, b)) => (std::process::Stdio::from(a), std::process::Stdio::from(b)),
        Err(_) => (std::process::Stdio::null(), std::process::Stdio::null()),
    };
    let cache = std::env::var_os("KAINOTE_CACHE_DIR")
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| home.join("cache").into_os_string());
    olog!("opening the Kainote app");
    let mut child = match Command::new(exe)
        .args(["--device", "pw3"])
        .env("HOME", &home)
        .env("KAINOTE_CACHE_DIR", cache)
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err)
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            olog!("could not start the Kainote app: {e}");
            return;
        }
    };
    let mut asked_to_stop: Option<Instant> = None;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                olog!("Kainote app closed ({status})");
                return;
            }
            Ok(None) => {}
            Err(e) => {
                olog!("lost the Kainote app: {e}");
                return;
            }
        }
        if stop_requested() {
            match asked_to_stop {
                // Give it a moment to save, then make sure it is gone.
                Some(t) if t.elapsed() > Duration::from_secs(5) => {
                    let _ = child.kill();
                }
                Some(_) => {}
                None => {
                    unsafe {
                        libc::kill(child.id() as i32, libc::SIGTERM);
                    }
                    asked_to_stop = Some(Instant::now());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Makes the resumed Kindle UI draw the whole screen again (the app drew over all of it).
/// The same steps as the Kainote.sh launcher.
fn refresh_kindle_screen() {
    std::thread::sleep(Duration::from_millis(300));
    lipc_set("com.lab126.winmgr", "RefreshScreen", "1");
    let quiet = |cmd: &mut Command| {
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if !quiet(Command::new("xrefresh").env("DISPLAY", ":0")) {
        quiet(Command::new("eips").arg("-f"));
    }
}

fn schedule(checks: &mut Vec<Instant>, now: Instant, after_ms: &[u64]) {
    checks.clear();
    checks.extend(after_ms.iter().map(|&ms| now + Duration::from_millis(ms)));
}

impl Overlay {
    /// Shows `text` in a black box near the bottom of the screen for `hold`, then puts back
    /// what was there (unless the Kindle has drawn over the box meanwhile).
    fn banner(&mut self, text: &str, hold: Duration) {
        if self.capture().is_none() {
            return;
        }
        let (w, h) = (self.canvas.width, self.canvas.height);
        let rect = Rect::new(48, h - 250, w - 96, 112);
        let before = self.canvas.pixels.clone();
        self.canvas.fill_rect(rect, 0);
        let size = 34.0;
        let style = FontStyle::SansBold;
        let fitted = self.text.fit_text(text, size, style, (rect.w - 48) as f32);
        let tw = self.text.measure_width(&fitted, size, style);
        let x = rect.x as i32 + ((rect.w as f32 - tw) / 2.0).max(24.0) as i32;
        let y = rect.y as i32 + (rect.h as i32 - size as i32) / 2 - 4;
        self.text.draw_text(
            &mut self.canvas,
            x,
            y,
            &fitted,
            size,
            255,
            style,
            Some(rect),
        );
        let drawn = self.canvas.pixels.clone();
        if let Err(e) = self.backend.present(&self.canvas, rect, RefreshMode::Crisp) {
            olog!("banner failed: {e:#}");
            return;
        }
        std::thread::sleep(hold);
        if self.backend.capture_screen(&mut self.canvas).is_err() {
            return;
        }
        let span = |y: u32| {
            let start = (y * w + rect.x) as usize;
            start..start + rect.w as usize
        };
        let untouched =
            (rect.y..rect.bottom()).all(|y| self.canvas.pixels[span(y)] == drawn[span(y)]);
        if untouched {
            for y in rect.y..rect.bottom() {
                self.canvas.pixels[span(y)].copy_from_slice(&before[span(y)]);
            }
            let _ = self.backend.present(&self.canvas, rect, RefreshMode::Crisp);
            self.backend.wait_for_screen();
        }
    }

    fn capture(&mut self) -> Option<PageSig> {
        if let Err(e) = self.backend.capture_screen(&mut self.canvas) {
            if !self.capture_failed {
                olog!("cannot read the screen: {e:#}");
                self.capture_failed = true;
            }
            return None;
        }
        self.capture_failed = false;
        PageSig::from_gray(&self.canvas.pixels, self.canvas.width, self.canvas.height)
    }

    /// Draws saved ink if the screen shows a page that has some.
    fn check_page(&mut self) {
        let Some(sig) = self.capture() else {
            return;
        };
        if self.shown == Some(sig.hash()) {
            return;
        }
        let Some(idx) = self.store.find_match(&sig) else {
            self.shown = None;
            return;
        };
        let page = self.store.page(idx);
        let full = self.canvas.full_rect();
        cards::draw_page_overlay(
            &mut self.canvas,
            &self.text,
            &page.ink.strokes,
            &page.ink.replies,
            full,
            false,
        );
        if let Err(e) = self
            .backend
            .present(&self.canvas, full, RefreshMode::FastUi)
        {
            olog!("drawing ink failed: {e:#}");
            return;
        }
        olog!(
            "page {} on screen: drew {} strokes, {} answers",
            page.id,
            page.ink.strokes.len(),
            page.ink.replies.len()
        );
        self.shown = PageSig::from_gray(&self.canvas.pixels, self.canvas.width, self.canvas.height)
            .map(|s| s.hash());
    }

    /// The writing session. Returns `true` when it opened the Kainote app, so the screen
    /// shows the reader again (not the overlay) and should be checked.
    fn annotate(&mut self) -> bool {
        olog!("opening the writing toolbar");
        // Let a page turn that the tap itself may have started finish drawing.
        std::thread::sleep(Duration::from_millis(350));
        lipc_set("com.lab126.powerd", "preventScreenSaver", "1");
        pause_kindle_ui();
        std::thread::sleep(Duration::from_millis(80));

        let result = if self.backend.set_touch_grab(true) {
            self.backend.drain_buttons();
            self.write_on_page()
        } else {
            // Without the grab the paused reader would replay every pen touch as taps
            // when it resumes.
            Err(anyhow::anyhow!("could not take the touchscreen"))
        };

        self.backend.set_touch_grab(false);
        let open_app = matches!(result, Ok(ExitReason::OpenApp));
        match result {
            Ok(reason) => olog!("closed ({reason:?})"),
            Err(e) => olog!("writing session failed: {e:#}"),
        }
        if open_app {
            // The Kindle UI stays paused while the app has the screen.
            run_kainote_app();
        }
        resume_kindle_ui();
        if open_app {
            refresh_kindle_screen();
        }
        lipc_set("com.lab126.powerd", "preventScreenSaver", "0");
        self.listener.drain();
        open_app
    }

    fn write_on_page(&mut self) -> Result<ExitReason> {
        let sig = self.capture().context("cannot read the page")?;
        let (w, h) = (self.canvas.width, self.canvas.height);
        let matched = self.store.find_match(&sig);
        let mut clean = self.canvas.pixels.clone();
        let (page_sig, strokes, replies) = match matched {
            Some(i) => {
                // The screen may still show this page's ink; use the stored clean page for
                // the text area so the eraser uncovers the real page.
                if let Some(png) = self.store.clean_page(i).filter(|p| p.len() == clean.len()) {
                    let start = (TOP_SKIP * w) as usize;
                    let end = ((h - BOTTOM_SKIP) * w) as usize;
                    clean[start..end].copy_from_slice(&png[start..end]);
                }
                let p = self.store.page(i);
                olog!("page {} ({} strokes)", p.id, p.ink.strokes.len());
                (p.sig.clone(), p.ink.strokes.clone(), p.ink.replies.clone())
            }
            None => (sig, Vec::new(), Vec::new()),
        };

        let mut ann = Annotator::new(
            clean,
            w,
            h,
            strokes,
            replies,
            self.text.clone(),
            self.asker.clone(),
        );
        ann.show(&mut self.backend)?;
        let reason = ann.run(&mut self.backend, IDLE, &stop_requested)?;
        ann.finish(&mut self.backend)?;
        self.backend.wait_for_screen();

        if ann.changed() {
            let (strokes, replies) = (ann.strokes().to_vec(), ann.replies().to_vec());
            let (n_strokes, n_replies) = (strokes.len(), replies.len());
            self.store
                .save(matched, &page_sig, ann.clean_page(), strokes, replies)
                .context("saving ink")?;
            olog!("saved {n_strokes} strokes, {n_replies} answers");
        }
        self.canvas.pixels.copy_from_slice(&ann.canvas.pixels);
        self.shown = PageSig::from_gray(&self.canvas.pixels, w, h).map(|s| s.hash());
        Ok(reason)
    }
}

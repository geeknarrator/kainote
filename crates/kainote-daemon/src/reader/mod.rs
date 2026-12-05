pub mod extract;
pub mod figures;
pub mod pipeline;
pub mod prompts;
pub mod sources;
pub mod state;
pub mod verify;
pub mod x;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Local, Timelike, Utc};

use crate::bots::parse_duration;
use crate::config::AppConfig;
use crate::server::HeavySemaphore;
use crate::store::Store;

use pipeline::{run_reader_pipeline_with_gate, source_kind_name, ReaderBotGate};
use state::{source_config_id, ReaderStateFile};

// Re-exported for CLI (`reader run`) and HTTP (`ServerState`) callers in `main.rs` and `server.rs`.
#[allow(unused_imports)]
pub use pipeline::{run_reader_pipeline, ReaderRunOptions, ReaderRunReport};
#[allow(dead_code)]
pub type ReaderScheduler = ReaderRunner;

/// Returns `true` when `(hour, minute)` falls inside `quiet_hours` (`"HH:MM-HH:MM"`),
/// handling both same-day windows (`"01:00-05:00"`) and overnight windows (`"23:00-06:30"`).
/// An empty or malformed string returns `false`.
pub fn is_in_quiet_hours(quiet_hours: &str, hour: u32, minute: u32) -> bool {
    let trimmed = quiet_hours.trim();
    if trimmed.is_empty() || hour >= 24 || minute >= 60 {
        return false;
    }
    let Some((start_raw, end_raw)) = trimmed
        .split_once('-')
        .or_else(|| trimmed.split_once('\u{2013}'))
    else {
        return false;
    };

    let Some(start_mins) = parse_hh_mm(start_raw, false) else {
        return false;
    };
    let Some(end_mins) = parse_hh_mm(end_raw, true) else {
        return false;
    };

    if start_mins == end_mins {
        return false;
    }

    let cur_mins = hour * 60 + minute;
    if start_mins < end_mins {
        cur_mins >= start_mins && cur_mins < end_mins
    } else {
        cur_mins >= start_mins || cur_mins < end_mins
    }
}

fn parse_hh_mm(raw: &str, allow_24_end: bool) -> Option<u32> {
    let (h_str, m_str) = raw.trim().split_once(':')?;
    let h: u32 = h_str.trim().parse().ok()?;
    let m: u32 = m_str.trim().parse().ok()?;
    if allow_24_end && h == 24 && m == 0 {
        return Some(24 * 60);
    }
    if h >= 24 || m >= 60 {
        return None;
    }
    Some(h * 60 + m)
}

/// Formats a human-readable summary of configured sources, last runs, next due timestamps,
/// seen count, per-source errors, and recent article outcomes for `kainote-daemon reader status`.
pub fn format_reader_status(data_dir: &Path) -> Result<String> {
    let cfg = AppConfig::reload(data_dir)?;
    let state = ReaderStateFile::load(data_dir)?;
    let now_epoch = Utc::now().timestamp();

    let mut out = String::new();
    out.push_str(&format!(
        "Reader configuration:\n  writer:             {}\n  search:             {}\n  default cadence:    {}\n  quiet hours:        {}\n  rewrite_over_pages: {}\n  condense_to_pages:  {}\n  seen items:         {}\n\n",
        cfg.reader.writer,
        cfg.reader.search.as_deref().unwrap_or("(none)"),
        cfg.reader.every,
        if cfg.reader.quiet_hours.trim().is_empty() {
            "(none)"
        } else {
            cfg.reader.quiet_hours.trim()
        },
        cfg.reader.rewrite_over_pages,
        cfg.reader.condense_to_pages,
        state.seen.len(),
    ));

    out.push_str(&format!("Sources ({}):\n", cfg.reader.sources.len()));
    if cfg.reader.sources.is_empty() {
        out.push_str("  (no sources configured)\n");
    } else {
        for (idx, source) in cfg.reader.sources.iter().enumerate() {
            let sid = source_config_id(idx, source);
            let kind_str = source_kind_name(source.kind);
            let cadence_str = source
                .every
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(cfg.reader.every.trim());
            let interval_secs = parse_duration(cadence_str)
                .unwrap_or(Duration::from_secs(6 * 3600))
                .as_secs() as i64;

            let last_run_ts = state.last_run.get(&sid).copied();
            let last_run_str = last_run_ts
                .map(format_epoch_utc)
                .unwrap_or_else(|| "never".into());

            let next_due_str = if !source.enabled {
                "disabled".to_string()
            } else if let Some(ts) = last_run_ts {
                let due_at = ts.saturating_add(interval_secs);
                if due_at <= now_epoch {
                    "due now".to_string()
                } else {
                    format_epoch_utc(due_at)
                }
            } else {
                "due now".to_string()
            };

            out.push_str(&format!(
                "  - {sid} [type={kind_str}, every={cadence_str}, enabled={}]\n      last_run: {last_run_str}  |  next_due: {next_due_str}\n",
                source.enabled
            ));
            if let Some(err) = state.last_error.get(&sid) {
                out.push_str(&format!("      last_error: {err}\n"));
            }
        }
    }

    if !state.last_outcomes.is_empty() {
        out.push_str("\nRecent outcomes:\n");
        let start = state.last_outcomes.len().saturating_sub(10);
        for line in &state.last_outcomes[start..] {
            out.push_str(&format!("  - {line}\n"));
        }
    }

    Ok(out)
}

fn format_epoch_utc(epoch: i64) -> String {
    DateTime::<Utc>::from_timestamp(epoch, 0)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| epoch.to_string())
}

/// RAII guard held by interactive HTTP endpoints (`/ask`, `/sketch-ask`) so the background
/// reader yields before starting any new bot calls while a user is waiting on the tablet.
pub struct InteractiveWaitGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for InteractiveWaitGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

struct RunningFlagGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for RunningFlagGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

/// Single-instance background reader runner and scheduler.
/// Coalesces overlapping triggers via `running` and yields to `interactive_waiters`.
#[derive(Clone)]
pub struct ReaderRunner {
    store: Arc<Store>,
    data_dir: PathBuf,
    running: Arc<AtomicBool>,
    pub interactive_waiters: Arc<AtomicUsize>,
    heavy_sem: Option<Arc<HeavySemaphore>>,
    stop: Arc<AtomicBool>,
}

#[allow(dead_code)]
impl ReaderRunner {
    pub fn new(store: Arc<Store>, data_dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            store,
            data_dir,
            running: Arc::new(AtomicBool::new(false)),
            interactive_waiters: Arc::new(AtomicUsize::new(0)),
            heavy_sem: None,
            stop: Arc::new(AtomicBool::new(false)),
        })
    }

    pub(crate) fn with_heavy_semaphore(
        store: Arc<Store>,
        data_dir: PathBuf,
        heavy_sem: Arc<HeavySemaphore>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            data_dir,
            running: Arc::new(AtomicBool::new(false)),
            interactive_waiters: Arc::new(AtomicUsize::new(0)),
            heavy_sem: Some(heavy_sem),
            stop: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub fn interactive_waiters(&self) -> &Arc<AtomicUsize> {
        &self.interactive_waiters
    }

    pub fn begin_interactive_wait(&self) -> InteractiveWaitGuard {
        self.interactive_waiters.fetch_add(1, Ordering::AcqRel);
        InteractiveWaitGuard {
            counter: Arc::clone(&self.interactive_waiters),
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    fn make_gate(&self) -> ReaderBotGate {
        ReaderBotGate {
            interactive_waiters: Arc::clone(&self.interactive_waiters),
            heavy_sem: self.heavy_sem.clone(),
        }
    }

    /// Runs the pipeline synchronously if no run is already active; returns `Ok(None)` when busy.
    pub fn run_if_idle(&self, opts: &ReaderRunOptions) -> Result<Option<ReaderRunReport>> {
        if self
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(None);
        }
        let _reset = RunningFlagGuard {
            flag: Arc::clone(&self.running),
        };
        let gate = self.make_gate();
        let report = run_reader_pipeline_with_gate(&self.store, &self.data_dir, opts, Some(&gate))?;
        Ok(Some(report))
    }

    /// Spawns an immediate background reader run (`force_all_due = true`) for `POST /reader/run`.
    /// Returns `true` when a new run was started, or `false` if a run is already in progress.
    pub fn trigger_async(&self) -> bool {
        if self
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }

        let runner = self.clone();
        thread::spawn(move || {
            let _reset = RunningFlagGuard {
                flag: Arc::clone(&runner.running),
            };
            let gate = runner.make_gate();
            let opts = ReaderRunOptions {
                force_all_due: true,
                ..ReaderRunOptions::default()
            };
            match run_reader_pipeline_with_gate(&runner.store, &runner.data_dir, &opts, Some(&gate))
            {
                Ok(rep) => {
                    println!(
                        "[reader] async run complete: {} docs pushed ({} candidates)",
                        rep.pushed_docs.len(),
                        rep.candidates_collected
                    );
                }
                Err(e) => {
                    eprintln!("[reader] async run failed: {e:#}");
                }
            }
        });
        true
    }

    /// Spawns the periodic background scheduler loop (checks every 60s, skips quiet hours,
    /// and runs only due sources).
    pub fn spawn_background_loop(self: &Arc<Self>) {
        let runner = Arc::clone(self);
        thread::spawn(move || loop {
            for _ in 0..60 {
                if runner.stop.load(Ordering::Acquire) {
                    return;
                }
                thread::sleep(Duration::from_secs(1));
            }
            if runner.stop.load(Ordering::Acquire) {
                return;
            }

            let quiet_hours = AppConfig::reload(&runner.data_dir)
                .map(|c| c.reader.quiet_hours)
                .unwrap_or_default();
            let now_local = Local::now();
            if is_in_quiet_hours(&quiet_hours, now_local.hour(), now_local.minute()) {
                continue;
            }

            if let Err(e) = runner.run_if_idle(&ReaderRunOptions::default()) {
                eprintln!("[reader] scheduled run failed: {e:#}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;
    use uuid::Uuid;

    use crate::config::{ReaderSourceConfig, ReaderSourceKind};

    #[test]
    fn quiet_hours_handles_overnight_same_day_and_empty_windows() {
        // Overnight window: 23:00-06:30
        assert!(!is_in_quiet_hours("23:00-06:30", 22, 59));
        assert!(is_in_quiet_hours("23:00-06:30", 23, 0));
        assert!(is_in_quiet_hours("23:00-06:30", 0, 15));
        assert!(is_in_quiet_hours("23:00-06:30", 6, 29));
        assert!(!is_in_quiet_hours("23:00-06:30", 6, 30));
        assert!(!is_in_quiet_hours("23:00-06:30", 14, 0));

        // Same-day window: 01:00-05:00
        assert!(!is_in_quiet_hours("01:00-05:00", 0, 59));
        assert!(is_in_quiet_hours("01:00-05:00", 1, 0));
        assert!(is_in_quiet_hours("01:00-05:00", 4, 59));
        assert!(!is_in_quiet_hours("01:00-05:00", 5, 0));

        // Empty or invalid windows never block runs
        assert!(!is_in_quiet_hours("", 2, 0));
        assert!(!is_in_quiet_hours("   ", 23, 30));
        assert!(!is_in_quiet_hours("invalid", 3, 0));
        assert!(!is_in_quiet_hours("04:00-04:00", 4, 0));
    }

    #[test]
    fn format_reader_status_displays_sources_errors_seen_and_outcomes() {
        let tmp = std::env::temp_dir().join(format!("kainote_reader_stat_{}", Uuid::new_v4()));
        let mut cfg = AppConfig::load_or_create(&tmp).unwrap();
        cfg.reader.sources = vec![ReaderSourceConfig {
            kind: ReaderSourceKind::Rss,
            name: Some("Marc Brooker".into()),
            every: Some("6h".into()),
            limit: Some(4),
            enabled: true,
            url: Some("https://brooker.co.za/blog/rss.xml".into()),
            categories: Vec::new(),
            query: None,
            mode: None,
        }];
        cfg.save(&tmp).unwrap();

        let mut state = ReaderStateFile::default();
        let sid = source_config_id(0, &cfg.reader.sources[0]);
        state.last_run.insert(sid.clone(), 1_700_000_000);
        state
            .last_error
            .insert(sid, "HTTP 503 Service Unavailable".into());
        state.mark_seen("url:https://brooker.co.za/blog/p1".into(), 1_700_000_000);
        state.record_outcome(
            "Bounded Compaction (MARC BROOKER) -> kept_original (3 pages) — 3 pages <= rewrite_over_pages (5)".into(),
        );
        state.save(&tmp).unwrap();

        let status = format_reader_status(&tmp).unwrap();
        assert!(status.contains("Marc Brooker"));
        assert!(status.contains("seen items:         1"));
        assert!(status.contains("HTTP 503 Service Unavailable"));
        assert!(status.contains("Bounded Compaction"));
        assert!(status.contains("kept_original"));

        // Best-effort cleanup of temporary test directory.
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn reader_runner_coalesces_overlapping_runs_and_yields_to_interactive_waiters() {
        let tmp = std::env::temp_dir().join(format!("kainote_runner_{}", Uuid::new_v4()));
        let store = Arc::new(Store::open(tmp.clone()).unwrap());
        let cfg = AppConfig::load_or_create(&tmp).unwrap();
        cfg.save(&tmp).unwrap();

        let sem = Arc::new(HeavySemaphore::new(1));
        let runner = ReaderRunner::with_heavy_semaphore(Arc::clone(&store), tmp.clone(), sem);

        // 1. Simulate active `running` flag -> `run_if_idle` and `trigger_async` coalesce cleanly.
        runner.running.store(true, Ordering::Release);
        assert!(runner
            .run_if_idle(&ReaderRunOptions::default())
            .unwrap()
            .is_none());
        assert!(!runner.trigger_async());
        runner.running.store(false, Ordering::Release);

        // 2. Interactive wait guard blocks `ReaderBotGate::acquire_slot` until dropped.
        let wait_guard = runner.begin_interactive_wait();
        assert_eq!(runner.interactive_waiters().load(Ordering::Acquire), 1);

        let acquired_flag = Arc::new(AtomicBool::new(false));
        let flag_bg = Arc::clone(&acquired_flag);
        let runner_bg = Arc::clone(&runner);
        let handle = thread::spawn(move || {
            let gate = runner_bg.make_gate();
            let _permit = gate.acquire_slot();
            flag_bg.store(true, Ordering::Release);
        });

        thread::sleep(Duration::from_millis(60));
        assert!(
            !acquired_flag.load(Ordering::Acquire),
            "reader gate must yield while an interactive ask is waiting"
        );

        drop(wait_guard);
        let start = Instant::now();
        while !acquired_flag.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            acquired_flag.load(Ordering::Acquire),
            "reader gate must proceed immediately once interactive ask finishes"
        );
        handle.join().unwrap();

        // Best-effort cleanup of temporary test directory.
        let _ = fs::remove_dir_all(&tmp);
    }
}

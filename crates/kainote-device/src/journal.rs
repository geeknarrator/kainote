use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use kainote_protocol::{Stamp, Stroke};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_shutdown_signal(_sig: i32) {
    SHUTDOWN_REQUESTED.store(true, Ordering::Relaxed);
}

#[cfg(unix)]
extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
}

/// Installs graceful shutdown handlers for `SIGTERM` (15) and `SIGINT` (2) on Unix targets.
pub fn install_signal_handlers() {
    #[cfg(unix)]
    {
        const SIGINT: i32 = 2;
        const SIGTERM: i32 = 15;
        unsafe {
            let _ = signal(SIGINT, on_shutdown_signal);
            let _ = signal(SIGTERM, on_shutdown_signal);
        }
    }
}

/// Returns `true` once `SIGTERM` or `SIGINT` has been received.
pub fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::Relaxed)
}

/// Returns a strictly monotonic millisecond timestamp so rapid same-millisecond strokes
/// always advance `updated_at_ms` and can never race with in-flight `mark_synced` calls.
pub fn monotonic_now_ms() -> u64 {
    static LAST_MS: Mutex<u64> = Mutex::new(0);
    let raw = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    if let Ok(mut guard) = LAST_MS.lock() {
        let next = raw.max(guard.saturating_add(1));
        *guard = next;
        next
    } else {
        raw
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalEntry {
    pub doc_id: String,
    pub title: String,
    pub is_sketch: bool,
    pub strokes: Vec<Stroke>,
    #[serde(default)]
    pub stamps: Vec<Stamp>,
    pub updated_at_ms: u64,
    pub synced: bool,
}

struct JournalQueue {
    pending: BTreeMap<String, JournalEntry>,
    write_gen: u64,
    flushed_gen: u64,
    closed: bool,
}

struct JournalWorkerState {
    dir: PathBuf,
    queue: Mutex<JournalQueue>,
    work_cv: Condvar,
    done_cv: Condvar,
    io_lock: Mutex<()>,
    #[cfg(test)]
    disk_writes: AtomicU64,
}

struct JournalInner {
    state: Arc<JournalWorkerState>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for JournalInner {
    fn drop(&mut self) {
        {
            let mut q = self.state.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.closed = true;
            self.state.work_cv.notify_all();
        }
        if let Some(handle) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            // Joining the background writer drains any remaining queued strokes on shutdown/drop.
            let _ = handle.join();
        }
    }
}

/// Crash-safe local flash journal for tablet strokes & stamps.
/// UI hot-path mutations enqueue onto a coalescing background writer via `save_async`,
/// while every disk write goes through `.tmp.<doc_id>.<uuid>` + `sync_all()` + atomic `rename`.
#[derive(Clone)]
pub struct LocalJournal {
    inner: Arc<JournalInner>,
}

impl fmt::Debug for LocalJournal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalJournal")
            .field("dir", &self.inner.state.dir)
            .finish()
    }
}

impl LocalJournal {
    pub fn open() -> Self {
        Self::open_at(default_journal_dir())
    }

    pub fn open_at(dir: PathBuf) -> Self {
        // Best-effort directory creation at startup; atomic_write_json retries create_dir_all on write.
        let _ = fs::create_dir_all(&dir);
        let state = Arc::new(JournalWorkerState {
            dir,
            queue: Mutex::new(JournalQueue {
                pending: BTreeMap::new(),
                write_gen: 0,
                flushed_gen: 0,
                closed: false,
            }),
            work_cv: Condvar::new(),
            done_cv: Condvar::new(),
            io_lock: Mutex::new(()),
            #[cfg(test)]
            disk_writes: AtomicU64::new(0),
        });
        let worker_state = Arc::clone(&state);
        let handle = thread::spawn(move || journal_worker_loop(worker_state));
        Self {
            inner: Arc::new(JournalInner {
                state,
                worker: Mutex::new(Some(handle)),
            }),
        }
    }

    /// Enqueues `entry` in memory (coalescing rapid strokes on the same `doc_id`) and wakes
    /// the background writer thread with zero syscalls or NAND `fsync` on the UI thread.
    pub fn save_async(&self, entry: JournalEntry) {
        let state = &self.inner.state;
        let mut q = state.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.pending.insert(entry.doc_id.clone(), entry);
        q.write_gen = q.write_gen.saturating_add(1);
        state.work_cv.notify_one();
    }

    /// Waits until all journal entries enqueued up to this call have been written and `fsync`ed.
    pub fn flush(&self) {
        let state = &self.inner.state;
        let mut q = state.queue.lock().unwrap_or_else(|e| e.into_inner());
        let target = q.write_gen;
        while q.flushed_gen < target && !q.closed {
            q = state.done_cv.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub fn save(&self, entry: &JournalEntry) {
        self.save_async(entry.clone());
        self.flush();
    }

    pub fn load(&self, doc_id: &str) -> Option<JournalEntry> {
        self.flush();
        let state = &self.inner.state;
        let _io = state.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        read_entry_unlocked(&state.dir, doc_id)
    }

    pub fn mark_synced(&self, doc_id: &str, synced_at_ms: u64) {
        self.flush();
        let state = &self.inner.state;
        let _io = state.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut entry) = read_entry_unlocked(&state.dir, doc_id) else {
            return;
        };
        if entry.updated_at_ms <= synced_at_ms && !entry.synced {
            entry.synced = true;
            write_entry_unlocked(state, &entry);
        }
    }

    pub fn remap_doc_id(&self, old_id: &str, new_id: &str) {
        if old_id == new_id {
            return;
        }
        self.flush();
        let state = &self.inner.state;
        let _io = state.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let old_path = entry_path(&state.dir, old_id);
        if let Some(mut entry) = read_entry_unlocked(&state.dir, old_id) {
            entry.doc_id = new_id.to_string();
            let should_write = match read_entry_unlocked(&state.dir, new_id) {
                Some(existing) => existing.updated_at_ms <= entry.updated_at_ms,
                None => true,
            };
            if should_write {
                write_entry_unlocked(state, &entry);
            }
        }
        // Safe to ignore NotFound if old_id had no persisted journal file.
        let _ = fs::remove_file(old_path);
    }

    pub fn remove(&self, doc_id: &str) {
        self.flush();
        let state = &self.inner.state;
        let _io = state.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        // Safe to ignore NotFound when deleting a doc without a local journal file.
        let _ = fs::remove_file(entry_path(&state.dir, doc_id));
    }

    pub fn list_unsynced(&self) -> Vec<JournalEntry> {
        self.flush();
        let state = &self.inner.state;
        let _io = state.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(read_dir) = fs::read_dir(&state.dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in read_dir.flatten() {
            let name = item.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.starts_with('.') || !name_str.ends_with(".json") {
                continue;
            }
            if let Ok(raw) = fs::read(item.path()) {
                if let Ok(entry) = serde_json::from_slice::<JournalEntry>(&raw) {
                    if !entry.synced {
                        out.push(entry);
                    }
                }
            }
        }
        out.sort_by_key(|e| e.updated_at_ms);
        out
    }
}

fn journal_worker_loop(state: Arc<JournalWorkerState>) {
    loop {
        let (batch, target_gen) = {
            let mut q = state.queue.lock().unwrap_or_else(|e| e.into_inner());
            while q.pending.is_empty() && !q.closed {
                q = state.work_cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
            if q.pending.is_empty() && q.closed {
                break;
            }
            let batch = std::mem::take(&mut q.pending);
            let gen = q.write_gen;
            (batch, gen)
        };

        {
            let _io = state.io_lock.lock().unwrap_or_else(|e| e.into_inner());
            for entry in batch.values() {
                write_entry_unlocked(&state, entry);
            }
        }

        {
            let mut q = state.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.flushed_gen = q.flushed_gen.max(target_gen);
            state.done_cv.notify_all();
        }
    }
}

fn entry_path(dir: &Path, doc_id: &str) -> PathBuf {
    dir.join(format!("{}.json", safe_stem(doc_id)))
}

fn read_entry_unlocked(dir: &Path, doc_id: &str) -> Option<JournalEntry> {
    let raw = fs::read(entry_path(dir, doc_id)).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn write_entry_unlocked(state: &JournalWorkerState, entry: &JournalEntry) {
    let stem = safe_stem(&entry.doc_id);
    let target = state.dir.join(format!("{stem}.json"));
    if let Err(err) = atomic_write_json(&state.dir, &target, &stem, entry) {
        eprintln!("[journal] failed writing {}: {err}", target.display());
    }
    #[cfg(test)]
    state.disk_writes.fetch_add(1, Ordering::Relaxed);
}

fn default_journal_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("KAINOTE_JOURNAL_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    #[cfg(target_os = "linux")]
    {
        if Path::new("/home/root").exists() {
            PathBuf::from("/home/root/.kainote_journal")
        } else if Path::new("/mnt/us").exists() {
            PathBuf::from("/mnt/us/kainote/journal")
        } else {
            PathBuf::from("/var/tmp/kainote_journal")
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        if let Ok(home) = std::env::var("HOME") {
            let trimmed = home.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed)
                    .join(".kainote")
                    .join("device_journal");
            }
        }
        PathBuf::from("/tmp/kainote_journal")
    }
}

fn safe_stem(doc_id: &str) -> String {
    let sanitized: String = doc_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "unnamed".to_string()
    } else {
        sanitized
    }
}

fn atomic_write_json(
    dir: &Path,
    target: &Path,
    stem: &str,
    entry: &JournalEntry,
) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let bytes = serde_json::to_vec(entry)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp_path = dir.join(format!(".tmp.{stem}.{}", Uuid::new_v4()));
    let write_res = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        // Best-effort cleanup of incomplete temp file on write/fsync failure.
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, target) {
        // Best-effort cleanup of temp file if atomic rename fails.
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kainote_protocol::{StrokePoint, ToolKind};

    fn sample_stroke(id: &str) -> Stroke {
        Stroke {
            id: id.to_string(),
            page: 0,
            tool: ToolKind::Pen,
            width: 3.8,
            points: vec![StrokePoint {
                x: 42.0,
                y: 84.0,
                pressure: 0.8,
            }],
            timestamp_ms: 100,
            author_is_ai: false,
        }
    }

    #[test]
    fn journal_save_mark_synced_guard_and_remap() {
        let dir = std::env::temp_dir().join(format!("kainote_journal_test_{}", Uuid::new_v4()));
        let journal = LocalJournal::open_at(dir.clone());

        let t1 = monotonic_now_ms();
        let entry1 = JournalEntry {
            doc_id: "local_abc123".into(),
            title: "Offline Sketch".into(),
            is_sketch: true,
            strokes: vec![sample_stroke("s1")],
            stamps: Vec::new(),
            updated_at_ms: t1,
            synced: false,
        };
        journal.save(&entry1);
        assert_eq!(journal.list_unsynced().len(), 1);

        // Simulate a newer stroke arriving before an older in-flight network call returns
        let t2 = monotonic_now_ms();
        assert!(t2 > t1);
        let mut entry2 = entry1.clone();
        entry2.strokes.push(sample_stroke("s2"));
        entry2.updated_at_ms = t2;
        journal.save(&entry2);

        // Stale mark_synced(t1) must NOT mark entry2 synced.
        journal.mark_synced("local_abc123", t1);
        assert!(!journal.load("local_abc123").unwrap().synced);
        assert_eq!(journal.list_unsynced().len(), 1);

        // Remap offline local_* ID to daemon ID
        journal.remap_doc_id("local_abc123", "doc_real_99");
        assert!(journal.load("local_abc123").is_none());
        let remapped = journal.load("doc_real_99").unwrap();
        assert_eq!(remapped.doc_id, "doc_real_99");
        assert_eq!(remapped.strokes.len(), 2);
        assert!(!remapped.synced);

        // Current mark_synced(t2) marks it synced cleanly
        journal.mark_synced("doc_real_99", t2);
        assert!(journal.load("doc_real_99").unwrap().synced);
        assert!(journal.list_unsynced().is_empty());

        journal.remove("doc_real_99");
        assert!(journal.load("doc_real_99").is_none());
        drop(journal);
        // Best-effort cleanup of test temp directory.
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_async_coalesces_rapid_strokes_with_linearizable_flush_and_mark_synced() {
        let dir =
            std::env::temp_dir().join(format!("kainote_journal_async_test_{}", Uuid::new_v4()));
        let journal = LocalJournal::open_at(dir.clone());

        // Hold io_lock while firing 20 rapid strokes to simulate a slow NAND fsync in progress:
        // proves save_async never blocks on disk I/O and coalesces intermediate strokes in memory.
        let mut strokes = Vec::new();
        let mut mid_ts = 0u64;
        let mut last_ts = 0u64;
        {
            let _slow_nand = journal.inner.state.io_lock.lock().unwrap();
            for i in 1..=20 {
                strokes.push(sample_stroke(&format!("s{i}")));
                let ts = monotonic_now_ms();
                if i == 10 {
                    mid_ts = ts;
                }
                last_ts = ts;
                journal.save_async(JournalEntry {
                    doc_id: "doc_coalesce".into(),
                    title: "Rapid Ink".into(),
                    is_sketch: false,
                    strokes: strokes.clone(),
                    stamps: Vec::new(),
                    updated_at_ms: ts,
                    synced: false,
                });
            }
        }

        journal.flush();
        let writes_after_burst = journal.inner.state.disk_writes.load(Ordering::Relaxed);
        assert!(
            (1..=2).contains(&writes_after_burst),
            "expected 20 rapid strokes to coalesce into 1..=2 disk writes, got {writes_after_burst}"
        );

        let loaded = journal.load("doc_coalesce").unwrap();
        assert_eq!(loaded.strokes.len(), 20);
        assert_eq!(loaded.updated_at_ms, last_ts);
        assert!(!loaded.synced);

        // Stale mark_synced(mid_ts) after coalesced strokes must NOT mark the newer state synced.
        journal.mark_synced("doc_coalesce", mid_ts);
        assert!(!journal.load("doc_coalesce").unwrap().synced);
        assert_eq!(journal.list_unsynced().len(), 1);

        // Enqueue one more async stroke and immediately call mark_synced WITHOUT manual flush():
        // mark_synced must flush pending writes first and linearize cleanly.
        strokes.push(sample_stroke("s21"));
        let final_ts = monotonic_now_ms();
        journal.save_async(JournalEntry {
            doc_id: "doc_coalesce".into(),
            title: "Rapid Ink".into(),
            is_sketch: false,
            strokes,
            stamps: Vec::new(),
            updated_at_ms: final_ts,
            synced: false,
        });
        journal.mark_synced("doc_coalesce", final_ts);

        let final_loaded = journal.load("doc_coalesce").unwrap();
        assert_eq!(final_loaded.strokes.len(), 21);
        assert_eq!(final_loaded.updated_at_ms, final_ts);
        assert!(final_loaded.synced);
        assert!(journal.list_unsynced().is_empty());

        drop(journal);
        // Best-effort cleanup of test temp directory.
        let _ = fs::remove_dir_all(&dir);
    }
}

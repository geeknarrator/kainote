use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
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

/// Crash-safe local flash journal for tablet strokes & stamps.
/// Every write goes through a unique `.tmp.<doc_id>.<uuid>` file + `sync_all()` + atomic `rename`.
#[derive(Debug, Clone)]
pub struct LocalJournal {
    dir: PathBuf,
}

impl LocalJournal {
    pub fn open() -> Self {
        Self::open_at(default_journal_dir())
    }

    pub fn open_at(dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&dir);
        Self { dir }
    }

    pub fn save(&self, entry: &JournalEntry) {
        let stem = safe_stem(&entry.doc_id);
        let target = self.dir.join(format!("{stem}.json"));
        let _ = atomic_write_json(&self.dir, &target, &stem, entry);
    }

    pub fn load(&self, doc_id: &str) -> Option<JournalEntry> {
        let path = self.entry_path(doc_id);
        let raw = fs::read(path).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    pub fn mark_synced(&self, doc_id: &str, synced_at_ms: u64) {
        let Some(mut entry) = self.load(doc_id) else {
            return;
        };
        if entry.updated_at_ms <= synced_at_ms && !entry.synced {
            entry.synced = true;
            self.save(&entry);
        }
    }

    pub fn remap_doc_id(&self, old_id: &str, new_id: &str) {
        if old_id == new_id {
            return;
        }
        let old_path = self.entry_path(old_id);
        if let Some(mut entry) = self.load(old_id) {
            entry.doc_id = new_id.to_string();
            let should_write = match self.load(new_id) {
                Some(existing) => existing.updated_at_ms <= entry.updated_at_ms,
                None => true,
            };
            if should_write {
                self.save(&entry);
            }
        }
        let _ = fs::remove_file(old_path);
    }

    pub fn remove(&self, doc_id: &str) {
        let _ = fs::remove_file(self.entry_path(doc_id));
    }

    pub fn list_unsynced(&self) -> Vec<JournalEntry> {
        let Ok(read_dir) = fs::read_dir(&self.dir) else {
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

    fn entry_path(&self, doc_id: &str) -> PathBuf {
        self.dir.join(format!("{}.json", safe_stem(doc_id)))
    }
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
        } else {
            PathBuf::from("/var/tmp/kainote_journal")
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        if let Ok(home) = std::env::var("HOME") {
            let trimmed = home.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join(".kainote").join("device_journal");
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
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, target) {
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

        // Stale mark_synced(t1) must NOT mark entry2 synced!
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
        let _ = fs::remove_dir_all(&dir);
    }
}

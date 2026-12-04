use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const SEEN_RETENTION_SECS: i64 = 120 * 86_400;
const MAX_OUTCOMES: usize = 50;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ReaderStateFile {
    /// Canonical candidate key -> unix timestamp (seconds) when pushed.
    pub seen: BTreeMap<String, i64>,
    /// Source identifier -> unix timestamp (seconds) of last run.
    pub last_run: BTreeMap<String, i64>,
    /// Source identifier -> last error string (cleared on clean run).
    pub last_error: BTreeMap<String, String>,
    /// Source identifier -> X `since_id` cursor (used in Phase 3).
    pub since_id: BTreeMap<String, String>,
    /// Recent human-readable outcome lines for `reader status`.
    pub last_outcomes: Vec<String>,
}

pub fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("reader/state.json")
}

pub fn source_id(idx: usize, kind_label: &str, name_or_url: Option<&str>) -> String {
    let kind = kind_label.trim();
    if let Some(label) = name_or_url.map(str::trim).filter(|s| !s.is_empty()) {
        format!("{kind}:{label}")
    } else {
        format!("{kind}:{idx}")
    }
}

pub fn source_config_id(idx: usize, source: &crate::config::ReaderSourceConfig) -> String {
    let kind = crate::reader::pipeline::source_kind_name(source.kind);
    let label = source
        .name
        .as_deref()
        .or(source.url.as_deref())
        .or(source.query.as_deref());
    source_id(idx, kind, label)
}

impl ReaderStateFile {
    pub fn state_path(data_dir: &Path) -> PathBuf {
        state_path(data_dir)
    }

    pub fn load(data_dir: &Path) -> Result<Self> {
        let path = Self::state_path(data_dir);
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read reader state {}", path.display()))?;
        serde_json::from_str(&raw)
            .with_context(|| format!("corrupt reader state JSON in {}", path.display()))
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let path = Self::state_path(data_dir);
        let bytes =
            serde_json::to_vec_pretty(self).context("failed to serialize reader state JSON")?;
        crate::store::atomic_write(&path, &bytes)
    }

    pub fn prune_seen(&mut self, now_epoch: i64) {
        self.seen
            .retain(|_, ts| now_epoch.saturating_sub(*ts) <= SEEN_RETENTION_SECS);
    }

    pub fn is_seen(&self, key: &str) -> bool {
        self.seen.contains_key(key)
    }

    pub fn mark_seen(&mut self, key: String, now_epoch: i64) {
        self.seen.insert(key, now_epoch);
    }

    pub fn record_outcome(&mut self, line: String) {
        self.last_outcomes.push(line);
        if self.last_outcomes.len() > MAX_OUTCOMES {
            let excess = self.last_outcomes.len() - MAX_OUTCOMES;
            self.last_outcomes.drain(0..excess);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let p = std::env::temp_dir().join(format!("kainote_{prefix}_{}", Uuid::new_v4()));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            // Best-effort cleanup of test temporary directory.
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_state_loads_default_and_atomic_round_trip_preserves_fields() {
        let tmp = TempDirGuard::new("reader_state_rt");
        let empty = ReaderStateFile::load(tmp.path()).unwrap();
        assert!(empty.seen.is_empty());
        assert!(empty.last_outcomes.is_empty());

        let mut st = ReaderStateFile::default();
        let src = source_id(0, "rss", Some("Marc Brooker"));
        assert_eq!(src, "rss:Marc Brooker");
        assert_eq!(source_id(2, "arxiv", None), "arxiv:2");
        assert_eq!(source_id(3, "x_bookmarks", Some("  ")), "x_bookmarks:3");

        st.mark_seen(
            "url:https://brooker.co.za/blog/lsm.html".into(),
            1_750_000_000,
        );
        st.last_run.insert(src.clone(), 1_750_000_123);
        st.last_error.insert("search:0".into(), "timeout".into());
        st.since_id
            .insert("x_timeline:1".into(), "1899999999".into());
        st.record_outcome("pushed `LSM Compaction` [MARC BROOKER]".into());

        st.save(tmp.path()).unwrap();
        assert!(ReaderStateFile::state_path(tmp.path()).is_file());

        let reloaded = ReaderStateFile::load(tmp.path()).unwrap();
        assert!(reloaded.is_seen("url:https://brooker.co.za/blog/lsm.html"));
        assert!(!reloaded.is_seen("url:https://brooker.co.za/blog/other.html"));
        assert_eq!(reloaded.last_run.get(&src), Some(&1_750_000_123));
        assert_eq!(
            reloaded.last_error.get("search:0").map(String::as_str),
            Some("timeout")
        );
        assert_eq!(
            reloaded.since_id.get("x_timeline:1").map(String::as_str),
            Some("1899999999")
        );
        assert_eq!(reloaded.last_outcomes.len(), 1);

        // Corrupt JSON surfaces an error with file path context.
        fs::write(ReaderStateFile::state_path(tmp.path()), b"{not valid json").unwrap();
        let err = ReaderStateFile::load(tmp.path()).unwrap_err();
        assert!(format!("{err:#}").contains("corrupt reader state JSON"));
    }

    #[test]
    fn prune_seen_enforces_120_day_retention_boundary() {
        let now = 1_800_000_000i64;
        let mut st = ReaderStateFile::default();
        st.mark_seen("keep:119d".into(), now - 119 * 86_400);
        st.mark_seen("keep:120d_exact".into(), now - 120 * 86_400);
        st.mark_seen("prune:121d".into(), now - 121 * 86_400);
        st.mark_seen("keep:future".into(), now + 60);

        st.prune_seen(now);

        assert!(st.is_seen("keep:119d"));
        assert!(st.is_seen("keep:120d_exact"));
        assert!(st.is_seen("keep:future"));
        assert!(!st.is_seen("prune:121d"));
    }

    #[test]
    fn record_outcome_retains_only_most_recent_50_lines() {
        let mut st = ReaderStateFile::default();
        for idx in 0..65 {
            st.record_outcome(format!("outcome #{idx}"));
        }
        assert_eq!(st.last_outcomes.len(), 50);
        assert_eq!(st.last_outcomes.first().unwrap(), "outcome #15");
        assert_eq!(st.last_outcomes.last().unwrap(), "outcome #64");
    }
}

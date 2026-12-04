use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use kainote_protocol::auth::hex_encode;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

fn default_backups_enabled() -> bool {
    true
}

fn default_backup_vault_dir() -> String {
    "~/Documents/Kainote-Archive".into()
}

fn default_backup_retention_days() -> u64 {
    7
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Shared 256-bit (64-char hex) secret for HMAC-SHA256 & Bearer HTTP authentication.
    pub auth_token: Option<String>,
    /// Enable automatic dual backups (human-readable Markdown/SVG vault + rolling .tar.gz snapshots).
    #[serde(default = "default_backups_enabled")]
    pub backups_enabled: bool,
    /// Path to human-readable archive vault (expands leading `~/`).
    #[serde(default = "default_backup_vault_dir")]
    pub backup_vault_dir: String,
    /// Days to retain rolling `.tar.gz` snapshots and transient task artifacts.
    #[serde(default = "default_backup_retention_days")]
    pub backup_retention_days: u64,
    pub reply: ReplyConfig,
    pub x_feed: XFeedConfig,
    pub papers_and_blogs: PapersAndBlogsConfig,
    pub inbox_watch: InboxWatchConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ReplyConfig {
    /// How handwritten questions are answered (hot-reloaded live from ~/.kainote/config.toml!):
    /// - "auto": uses custom `command` -> API key -> local `claude` CLI -> `gemini` CLI -> `codex` CLI -> queue.
    /// - "claude-cli": uses your local logged-in `claude` CLI (zero API keys; optional `cli_model`).
    /// - "gemini-cli": uses your local logged-in `gemini` CLI (zero API keys; optional `cli_model`).
    /// - "codex-cli": uses your local logged-in `codex` CLI (zero API keys; optional `cli_model`).
    /// - "command": runs any custom shell command (`reply.command`) with $KAINOTE_CROP_PATH and $KAINOTE_PROMPT.
    /// - "claude" / "gemini": direct REST API call using `claude_api_key` / `gemini_api_key`.
    /// - "agent": pure queue mode (`~/.kainote/questions/pending/`) for Antigravity or external agents.
    /// - "mock": instant local echo reply for offline simulator testing.
    pub provider: String,
    /// Optional model override passed to local CLI agents (e.g. "sonnet", "haiku", "opus", "gemini-2.5-pro").
    pub cli_model: Option<String>,
    /// Optional local CLI command when `provider = "command"` (uses your existing CLI login, zero API keys).
    /// Receives env vars: KAINOTE_CROP_PATH (PNG path), KAINOTE_PROMPT (full prompt), KAINOTE_CONTEXT (anchored paragraph).
    /// Example (Claude Code CLI): "claude -p \"$KAINOTE_PROMPT (inspect image: $KAINOTE_CROP_PATH)\""
    /// Example (Gemini CLI):      "gemini -p \"$KAINOTE_PROMPT @$KAINOTE_CROP_PATH\""
    pub command: Option<String>,
    /// Badge shown on comment cards when using `provider = "command"`.
    pub command_badge: String,
    pub claude_api_key: Option<String>,
    pub claude_model: String,
    pub gemini_api_key: Option<String>,
    pub gemini_model: String,
    /// Target maximum word count so replies stay concise and readable on e-ink.
    pub max_words: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct XFeedConfig {
    /// Optional built-in Grok API fetcher (leave disabled / keyless if your own Grok agent pushes to `~/.kainote/inbox/x_feed/` or `POST /docs`).
    pub enabled: bool,
    pub xai_api_key: Option<String>,
    pub model: String,
    pub refresh_minutes: u64,
    pub topics: Vec<String>,
    pub accounts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PapersAndBlogsConfig {
    /// Free public feeds (arXiv + RSS/Atom blogs) — zero API keys required!
    pub enabled: bool,
    pub refresh_minutes: u64,
    pub arxiv_categories: Vec<String>,
    pub arxiv_max_results: usize,
    pub rss_feeds: Vec<RssFeedSource>,
    pub max_items_per_feed: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RssFeedSource {
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct InboxWatchConfig {
    pub enabled: bool,
    /// Optional override directory; defaults to `<data_dir>/inbox` (with subfolders `plans/`, `x_feed/`, `articles/`).
    pub dir: Option<PathBuf>,
}

impl Default for ReplyConfig {
    fn default() -> Self {
        Self {
            provider: "auto".into(),
            cli_model: None,
            command: None,
            command_badge: "AGENT".into(),
            claude_api_key: None,
            claude_model: "claude-sonnet-4-5".into(),
            gemini_api_key: None,
            gemini_model: "gemini-2.5-flash".into(),
            max_words: 60,
        }
    }
}

impl Default for XFeedConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            xai_api_key: None,
            model: "grok-3-mini".into(),
            refresh_minutes: 240,
            topics: vec![
                "Database internals, storage engines, query optimizers".into(),
                "AI agents, LLM inference & reasoning research".into(),
                "Distributed systems, Rust & systems engineering".into(),
            ],
            accounts: vec![],
        }
    }
}

impl Default for PapersAndBlogsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            refresh_minutes: 360,
            arxiv_categories: vec![
                "cs.DB".into(),
                "cs.AI".into(),
                "cs.SE".into(),
                "cs.DC".into(),
            ],
            arxiv_max_results: 8,
            rss_feeds: vec![
                RssFeedSource {
                    name: "Martin Kleppmann".into(),
                    url: "https://martin.kleppmann.com/feed.xml".into(),
                },
                RssFeedSource {
                    name: "Marc Brooker".into(),
                    url: "https://brooker.co.za/blog/rss.xml".into(),
                },
                RssFeedSource {
                    name: "Phil Eaton (Notes on DBs & Systems)".into(),
                    url: "https://notes.eatonphil.com/rss.xml".into(),
                },
                RssFeedSource {
                    name: "Lil'Log (AI Research)".into(),
                    url: "https://lilianweng.github.io/index.xml".into(),
                },
                RssFeedSource {
                    name: "Simon Willison".into(),
                    url: "https://simonwillison.net/atom/everything/".into(),
                },
                RssFeedSource {
                    name: "Dan Luu".into(),
                    url: "https://danluu.com/atom.xml".into(),
                },
            ],
            max_items_per_feed: 2,
        }
    }
}

impl Default for InboxWatchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dir: None,
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            auth_token: None,
            backups_enabled: default_backups_enabled(),
            backup_vault_dir: default_backup_vault_dir(),
            backup_retention_days: default_backup_retention_days(),
            reply: ReplyConfig::default(),
            x_feed: XFeedConfig::default(),
            papers_and_blogs: PapersAndBlogsConfig::default(),
            inbox_watch: InboxWatchConfig::default(),
        }
    }
}

pub fn generate_secret_hex() -> String {
    let mut buf = [0u8; 32];
    let urandom_ok = fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    if !urandom_ok {
        buf[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        buf[16..32].copy_from_slice(Uuid::new_v4().as_bytes());
    }
    hex_encode(&buf)
}

#[cfg(unix)]
fn tighten_permissions_0600(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::metadata(path).with_context(|| format!("failed to stat {}", path.display()))?;
    if meta.permissions().mode() & 0o777 != 0o600 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to set 0600 permissions on {}", path.display()))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn tighten_permissions_0600(_path: &Path) -> Result<()> {
    Ok(())
}

fn write_config_0600(path: &Path, contents: &str) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent)?;
    }
    let nonce = &Uuid::new_v4().to_string()[..8];
    let tmp_path = parent.join(format!(".tmp.config.toml.{nonce}"));

    let res = (|| -> Result<()> {
        let mut file = fs::File::create(&tmp_path)
            .with_context(|| format!("failed to create {}", tmp_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .with_context(|| format!("failed to chmod 0600 {}", tmp_path.display()))?;
        }
        file.write_all(contents.as_bytes())
            .with_context(|| format!("failed to write {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to fsync {}", tmp_path.display()))?;
        drop(file);
        fs::rename(&tmp_path, path).with_context(|| {
            format!(
                "failed to rename {} -> {}",
                tmp_path.display(),
                path.display()
            )
        })?;
        tighten_permissions_0600(path)?;
        Ok(())
    })();

    if res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    res
}

impl AppConfig {
    pub fn load_or_create(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join("config.toml");
        if !path.exists() {
            fs::create_dir_all(data_dir)?;
            let default_cfg = Self {
                auth_token: Some(generate_secret_hex()),
                ..Self::default()
            };
            let header = "# Kainote Companion Daemon Configuration\n\
# Zero API keys required! By default:\n\
#   - Agents drop Markdown into ~/.kainote/inbox/{plans,x_feed,articles}/ or POST /docs\n\
#   - Public arXiv + RSS engineering blogs sync automatically without keys\n\
#   - Margin notes queue for your independent agents (`provider = \"agent\"`), OR set `provider = \"command\"`\n\
#     with your already-logged-in local `claude` / `gemini` CLI.\n\n";
            let body = toml::to_string_pretty(&default_cfg)?;
            write_config_0600(&path, &format!("{header}{body}"))?;
            return Ok(default_cfg);
        }

        tighten_permissions_0600(&path)?;
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let mut cfg: Self =
            toml::from_str(&raw).with_context(|| format!("failed to parse {}", path.display()))?;

        let missing_secret = cfg
            .auth_token
            .as_deref()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true);
        if missing_secret {
            cfg.auth_token = Some(generate_secret_hex());
            cfg.save(data_dir)?;
        }

        Ok(cfg)
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let path = data_dir.join("config.toml");
        fs::create_dir_all(data_dir)?;
        let header = "# Kainote Companion Daemon Configuration\n\
# Hot-reloaded on every [ASK AI] — edit [reply] or run `kainote-daemon set-agent <provider>`.\n\
# Providers: auto | claude-cli | gemini-cli | codex-cli | command | claude | gemini | agent | mock\n\n";
        let body = toml::to_string_pretty(self)?;
        write_config_0600(&path, &format!("{header}{body}"))
    }

    pub fn resolved_vault_dir(&self) -> PathBuf {
        let raw = self.backup_vault_dir.trim();
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        if raw == "~" {
            PathBuf::from(home)
        } else if let Some(rest) = raw.strip_prefix("~/") {
            PathBuf::from(home).join(rest)
        } else {
            PathBuf::from(raw)
        }
    }

    pub fn claude_key(&self) -> Option<String> {
        self.reply
            .claude_api_key
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
            .filter(|s| !s.trim().is_empty())
    }

    pub fn gemini_key(&self) -> Option<String> {
        self.reply
            .gemini_api_key
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| std::env::var("GEMINI_API_KEY").ok())
            .filter(|s| !s.trim().is_empty())
    }

    pub fn xai_key(&self) -> Option<String> {
        self.x_feed
            .xai_api_key
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| std::env::var("XAI_API_KEY").ok())
            .filter(|s| !s.trim().is_empty())
    }

    pub fn inbox_dir(&self, data_dir: &Path) -> PathBuf {
        self.inbox_watch
            .dir
            .clone()
            .unwrap_or_else(|| data_dir.join("inbox"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_0600_secret_and_migrates_legacy_config() {
        let tmp = std::env::temp_dir().join(format!("kainote_cfg_test_{}", Uuid::new_v4()));
        let cfg = AppConfig::load_or_create(&tmp).unwrap();
        let tok = cfg
            .auth_token
            .as_deref()
            .expect("auth_token must be generated");
        assert_eq!(tok.len(), 64);
        assert!(tok.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(cfg.backups_enabled);
        assert_eq!(cfg.backup_vault_dir, "~/Documents/Kainote-Archive");
        assert_eq!(cfg.backup_retention_days, 7);

        let cfg_path = tmp.join("config.toml");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            // Simulate legacy config with loose 0644 permissions and blank auth_token
            fs::write(
                &cfg_path,
                "auth_token = \"   \"\n[reply]\nprovider = \"mock\"\n",
            )
            .unwrap();
            fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o644)).unwrap();

            let migrated = AppConfig::load_or_create(&tmp).unwrap();
            let new_tok = migrated.auth_token.as_deref().unwrap();
            assert_eq!(new_tok.len(), 64);
            assert_eq!(migrated.reply.provider, "mock");
            assert!(migrated.backups_enabled);
            assert_eq!(migrated.backup_retention_days, 7);
            let mode_after = fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode_after, 0o600);
        }

        let resolved = cfg.resolved_vault_dir();
        assert!(resolved.ends_with("Documents/Kainote-Archive"));

        let _ = fs::remove_dir_all(&tmp);
    }
}

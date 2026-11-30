use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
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
            reply: ReplyConfig::default(),
            x_feed: XFeedConfig::default(),
            papers_and_blogs: PapersAndBlogsConfig::default(),
            inbox_watch: InboxWatchConfig::default(),
        }
    }
}

impl AppConfig {
    pub fn load_or_create(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join("config.toml");
        if !path.exists() {
            fs::create_dir_all(data_dir)?;
            let default_cfg = Self::default();
            let header = "# Kainote Companion Daemon Configuration\n\
# Zero API keys required! By default:\n\
#   - Agents drop Markdown into ~/.kainote/inbox/{plans,x_feed,articles}/ or POST /docs\n\
#   - Public arXiv + RSS engineering blogs sync automatically without keys\n\
#   - Margin notes queue for your independent agents (`provider = \"agent\"`), OR set `provider = \"command\"`\n\
#     with your already-logged-in local `claude` / `gemini` CLI.\n\n";
            let body = toml::to_string_pretty(&default_cfg)?;
            fs::write(&path, format!("{header}{body}"))
                .with_context(|| format!("failed to write {}", path.display()))?;
            return Ok(default_cfg);
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse {}", path.display()))?;
        Ok(cfg)
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let path = data_dir.join("config.toml");
        fs::create_dir_all(data_dir)?;
        let header = "# Kainote Companion Daemon Configuration\n\
# Hot-reloaded on every [ASK AI] — edit [reply] or run `kainote-daemon set-agent <provider>`.\n\
# Providers: auto | claude-cli | gemini-cli | codex-cli | command | claude | gemini | agent | mock\n\n";
        let body = toml::to_string_pretty(self)?;
        fs::write(&path, format!("{header}{body}"))
            .with_context(|| format!("failed to write {}", path.display()))?;
        Ok(())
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

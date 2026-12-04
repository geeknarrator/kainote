use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use kainote_protocol::auth::hex_encode;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::bots::{default_bot_timeout, BotConfig, BotKind, SearchTool};
use crate::extensions::ExtensionsConfig;

const CONFIG_HEADER: &str = "# Kainote Companion Daemon Configuration\n\
# Bots are defined once under [bots.<name>]; roles (`reply`, `sketch`, `reader.writer`, `reader.search`) refer to a bot by name.\n\
# Set `reply = \"\"` to queue margin questions without calling any bot.\n\n";

fn default_true() -> bool {
    true
}

fn default_backups_enabled() -> bool {
    true
}

fn default_backup_vault_dir() -> String {
    "~/Documents/Kainote-Archive".into()
}

fn default_backup_retention_days() -> u64 {
    7
}

fn default_reply_bot() -> String {
    "claude".into()
}

fn default_sketch_bot() -> String {
    "claude".into()
}

fn default_reply_max_words() -> usize {
    60
}

pub fn default_claude_bot() -> BotConfig {
    BotConfig {
        kind: BotKind::Cli,
        command: vec![
            "claude".into(),
            "-p".into(),
            "--tools".into(),
            "".into(),
            "--no-session-persistence".into(),
        ],
        base_url: None,
        model: None,
        api_key: None,
        search: Vec::new(),
        timeout: default_bot_timeout(),
    }
}

fn default_bots() -> BTreeMap<String, BotConfig> {
    let mut map = BTreeMap::new();
    map.insert("claude".into(), default_claude_bot());
    map
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReaderSourceKind {
    XBookmarks,
    XTimeline,
    Rss,
    Arxiv,
    Search,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReaderSourceConfig {
    #[serde(rename = "type")]
    pub kind: ReaderSourceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

impl ReaderSourceConfig {
    fn default_rss(name: &str, url: &str) -> Self {
        Self {
            kind: ReaderSourceKind::Rss,
            name: Some(name.into()),
            every: None,
            limit: None,
            enabled: true,
            url: Some(url.into()),
            categories: Vec::new(),
            query: None,
            mode: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReaderConfig {
    pub writer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_client_id: Option<String>,
    pub every: String,
    pub quiet_hours: String,
    pub max_articles_per_run: usize,
    pub rewrite_over_pages: usize,
    pub condense_to_pages: usize,
    pub interests: Vec<String>,
    pub avoid: Vec<String>,
    pub prompts_dir: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub math_command: Vec<String>,
    pub sources: Vec<ReaderSourceConfig>,
}

impl ReaderConfig {
    /// Returns the configured search bot name, treating `None` and empty/whitespace strings as `None`.
    #[allow(dead_code)]
    pub fn search_bot_name(&self) -> Option<&str> {
        self.search
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

impl Default for ReaderConfig {
    fn default() -> Self {
        Self {
            writer: "claude".into(),
            search: None,
            x_client_id: None,
            every: "6h".into(),
            quiet_hours: "23:00-06:30".into(),
            max_articles_per_run: 6,
            rewrite_over_pages: 5,
            condense_to_pages: 4,
            interests: vec![
                "Database internals, storage engines, query optimizers".into(),
                "AI agents, LLM inference and reasoning research".into(),
                "Distributed systems, Rust and systems engineering".into(),
            ],
            avoid: vec!["crypto prices".into(), "engagement bait".into()],
            prompts_dir: String::new(),
            math_command: Vec::new(),
            sources: vec![
                ReaderSourceConfig::default_rss(
                    "Martin Kleppmann",
                    "https://martin.kleppmann.com/feed.xml",
                ),
                ReaderSourceConfig::default_rss(
                    "Marc Brooker",
                    "https://brooker.co.za/blog/rss.xml",
                ),
                ReaderSourceConfig::default_rss(
                    "Phil Eaton",
                    "https://notes.eatonphil.com/rss.xml",
                ),
                ReaderSourceConfig::default_rss(
                    "Lil'Log",
                    "https://lilianweng.github.io/index.xml",
                ),
                ReaderSourceConfig::default_rss(
                    "Simon Willison",
                    "https://simonwillison.net/atom/everything/",
                ),
                ReaderSourceConfig::default_rss("Dan Luu", "https://danluu.com/atom.xml"),
                ReaderSourceConfig {
                    kind: ReaderSourceKind::Arxiv,
                    name: Some("arXiv".into()),
                    every: None,
                    limit: None,
                    enabled: true,
                    url: None,
                    categories: vec![
                        "cs.DB".into(),
                        "cs.AI".into(),
                        "cs.SE".into(),
                        "cs.DC".into(),
                    ],
                    query: None,
                    mode: None,
                },
            ],
        }
    }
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
    /// Bot name in `bots` for inline margin replies (`""` queues PendingQuestion without calling any bot).
    #[serde(default = "default_reply_bot")]
    pub reply: String,
    /// Bot name in `bots` for Sketchpad asks.
    #[serde(default = "default_sketch_bot")]
    pub sketch: String,
    /// Target maximum word count so margin replies stay concise on e-ink.
    #[serde(default = "default_reply_max_words")]
    pub reply_max_words: usize,
    /// Named bot definitions (`cli`, `anthropic`, `xai`, `openai`).
    #[serde(default = "default_bots")]
    pub bots: BTreeMap<String, BotConfig>,
    /// Curated e-ink reader pipeline and source schedule.
    pub reader: ReaderConfig,
    /// Optional extension runner settings (`disabled = [...]`).
    #[serde(default)]
    pub extensions: ExtensionsConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            auth_token: None,
            backups_enabled: default_backups_enabled(),
            backup_vault_dir: default_backup_vault_dir(),
            backup_retention_days: default_backup_retention_days(),
            reply: default_reply_bot(),
            sketch: default_sketch_bot(),
            reply_max_words: default_reply_max_words(),
            bots: default_bots(),
            reader: ReaderConfig::default(),
            extensions: ExtensionsConfig::default(),
        }
    }
}

#[derive(Deserialize)]
#[serde(default)]
struct LegacyReplyConfig {
    provider: String,
    cli_model: Option<String>,
    command: Option<String>,
    claude_api_key: Option<String>,
    claude_model: String,
    gemini_api_key: Option<String>,
    gemini_model: String,
    max_words: usize,
}

impl Default for LegacyReplyConfig {
    fn default() -> Self {
        Self {
            provider: "auto".into(),
            cli_model: None,
            command: None,
            claude_api_key: None,
            claude_model: "claude-sonnet-4-5".into(),
            gemini_api_key: None,
            gemini_model: "gemini-2.5-flash".into(),
            max_words: default_reply_max_words(),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LegacyReplyField {
    BotName(String),
    Table(LegacyReplyConfig),
}

#[derive(Deserialize)]
#[serde(default)]
struct LegacyXFeedConfig {
    enabled: bool,
    xai_api_key: Option<String>,
    model: String,
    refresh_minutes: u64,
    topics: Vec<String>,
    accounts: Vec<String>,
}

impl Default for LegacyXFeedConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            xai_api_key: None,
            model: "grok-3-mini".into(),
            refresh_minutes: 240,
            topics: Vec::new(),
            accounts: Vec::new(),
        }
    }
}

#[derive(Deserialize)]
struct LegacyRssFeedSource {
    name: String,
    url: String,
}

#[derive(Deserialize)]
#[serde(default)]
struct LegacyPapersAndBlogsConfig {
    enabled: bool,
    refresh_minutes: u64,
    arxiv_categories: Vec<String>,
    arxiv_max_results: usize,
    rss_feeds: Vec<LegacyRssFeedSource>,
    max_items_per_feed: usize,
}

impl Default for LegacyPapersAndBlogsConfig {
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
            rss_feeds: Vec::new(),
            max_items_per_feed: 2,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct LegacyAppConfig {
    auth_token: Option<String>,
    #[serde(default = "default_backups_enabled")]
    backups_enabled: bool,
    #[serde(default = "default_backup_vault_dir")]
    backup_vault_dir: String,
    #[serde(default = "default_backup_retention_days")]
    backup_retention_days: u64,
    reply: Option<LegacyReplyField>,
    sketch: Option<String>,
    reply_max_words: Option<usize>,
    bots: BTreeMap<String, BotConfig>,
    reader: Option<ReaderConfig>,
    #[serde(default)]
    extensions: ExtensionsConfig,
    x_feed: Option<LegacyXFeedConfig>,
    papers_and_blogs: Option<LegacyPapersAndBlogsConfig>,
}

fn migrate_reply_table(
    rep: LegacyReplyConfig,
    bots: &mut BTreeMap<String, BotConfig>,
) -> Result<(String, String, usize)> {
    let cli_model = rep
        .cli_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cmd_str = rep
        .command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let claude_key = rep
        .claude_api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let gemini_key = rep
        .gemini_api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let raw_pref = rep.provider.trim().to_ascii_lowercase();
    let effective = if raw_pref == "auto" {
        if cmd_str.is_some() {
            "command"
        } else if claude_key.is_some() {
            "claude"
        } else if gemini_key.is_some() {
            "gemini"
        } else {
            "claude-cli"
        }
    } else {
        raw_pref.as_str()
    };

    let (reply_role, sketch_role): (String, String) = match effective {
        "gemini-cli" => {
            let mut command = vec!["gemini".into(), "-p".into()];
            if let Some(m) = cli_model {
                command.push("-m".into());
                command.push(m.into());
            }
            bots.insert(
                "gemini".into(),
                BotConfig {
                    kind: BotKind::Cli,
                    command,
                    base_url: None,
                    model: None,
                    api_key: None,
                    search: Vec::new(),
                    timeout: default_bot_timeout(),
                },
            );
            ("gemini".into(), "gemini".into())
        }
        "codex-cli" => {
            let mut command = vec![
                "codex".into(),
                "exec".into(),
                "--sandbox".into(),
                "read-only".into(),
                "--skip-git-repo-check".into(),
            ];
            if let Some(m) = cli_model {
                command.push("-m".into());
                command.push(m.into());
            }
            bots.insert(
                "codex".into(),
                BotConfig {
                    kind: BotKind::Cli,
                    command,
                    base_url: None,
                    model: None,
                    api_key: None,
                    search: Vec::new(),
                    timeout: default_bot_timeout(),
                },
            );
            ("codex".into(), "codex".into())
        }
        "command" => {
            let cmd = cmd_str
                .context("legacy [reply] provider = \"command\" is missing `command` string")?;
            bots.insert(
                "command".into(),
                BotConfig {
                    kind: BotKind::Cli,
                    command: vec!["sh".into(), "-c".into(), cmd.into()],
                    base_url: None,
                    model: None,
                    api_key: None,
                    search: Vec::new(),
                    timeout: default_bot_timeout(),
                },
            );
            ("command".into(), "command".into())
        }
        "claude" => {
            bots.insert(
                "claude_api".into(),
                BotConfig {
                    kind: BotKind::Anthropic,
                    command: Vec::new(),
                    base_url: None,
                    model: Some(rep.claude_model),
                    api_key: Some(
                        claude_key
                            .map(str::to_string)
                            .unwrap_or_else(|| "env:ANTHROPIC_API_KEY".into()),
                    ),
                    search: Vec::new(),
                    timeout: default_bot_timeout(),
                },
            );
            ("claude_api".into(), "claude_api".into())
        }
        "gemini" => {
            bots.insert(
                "gemini_api".into(),
                BotConfig {
                    kind: BotKind::Openai,
                    command: Vec::new(),
                    base_url: Some(
                        "https://generativelanguage.googleapis.com/v1beta/openai".into(),
                    ),
                    model: Some(rep.gemini_model),
                    api_key: Some(
                        gemini_key
                            .map(str::to_string)
                            .unwrap_or_else(|| "env:GEMINI_API_KEY".into()),
                    ),
                    search: Vec::new(),
                    timeout: default_bot_timeout(),
                },
            );
            ("gemini_api".into(), "gemini_api".into())
        }
        "agent" => {
            bots.entry("claude".into())
                .or_insert_with(default_claude_bot);
            (String::new(), "claude".into())
        }
        _ => {
            let mut bot = default_claude_bot();
            if let Some(m) = cli_model {
                bot.command.push("--model".into());
                bot.command.push(m.into());
            }
            bots.insert("claude".into(), bot);
            ("claude".into(), "claude".into())
        }
    };

    Ok((reply_role, sketch_role, rep.max_words))
}

pub fn migrate_legacy(config_path: &Path, raw: &str) -> Result<Option<String>> {
    let val: toml::Value = toml::from_str(raw)
        .with_context(|| format!("failed to parse TOML in {}", config_path.display()))?;
    let has_legacy = ["reply", "x_feed", "papers_and_blogs", "inbox_watch"]
        .iter()
        .any(|key| val.get(*key).is_some_and(|v| v.is_table()));
    if !has_legacy {
        return Ok(None);
    }

    let mut bak_os = config_path.as_os_str().to_os_string();
    bak_os.push(".bak");
    let bak_path = PathBuf::from(bak_os);
    write_config_0600(&bak_path, raw)
        .with_context(|| format!("failed writing legacy backup {}", bak_path.display()))?;

    let legacy: LegacyAppConfig = toml::from_str(raw).with_context(|| {
        format!(
            "failed deserializing legacy config {}",
            config_path.display()
        )
    })?;

    let mut bots = legacy.bots;
    let (reply_role, sketch_role, reply_max_words) = match legacy.reply {
        Some(LegacyReplyField::Table(rep)) => migrate_reply_table(rep, &mut bots)?,
        Some(LegacyReplyField::BotName(name)) => (
            name,
            legacy.sketch.unwrap_or_else(default_sketch_bot),
            legacy
                .reply_max_words
                .unwrap_or_else(default_reply_max_words),
        ),
        None => (
            default_reply_bot(),
            legacy.sketch.unwrap_or_else(default_sketch_bot),
            legacy
                .reply_max_words
                .unwrap_or_else(default_reply_max_words),
        ),
    };

    let mut reader = legacy.reader.unwrap_or_default();
    if reader.writer == "claude" {
        bots.entry("claude".into())
            .or_insert_with(default_claude_bot);
    }

    if let Some(pb) = &legacy.papers_and_blogs {
        let every = (pb.refresh_minutes > 0).then(|| format!("{}m", pb.refresh_minutes));
        let rss_limit = (pb.max_items_per_feed > 0).then_some(pb.max_items_per_feed);
        let mut sources = Vec::new();
        for feed in &pb.rss_feeds {
            sources.push(ReaderSourceConfig {
                kind: ReaderSourceKind::Rss,
                name: Some(feed.name.clone()),
                every: every.clone(),
                limit: rss_limit,
                enabled: pb.enabled,
                url: Some(feed.url.clone()),
                categories: Vec::new(),
                query: None,
                mode: None,
            });
        }
        if !pb.arxiv_categories.is_empty() {
            sources.push(ReaderSourceConfig {
                kind: ReaderSourceKind::Arxiv,
                name: Some("arXiv".into()),
                every,
                limit: (pb.arxiv_max_results > 0).then_some(pb.arxiv_max_results),
                enabled: pb.enabled,
                url: None,
                categories: pb.arxiv_categories.clone(),
                query: None,
                mode: None,
            });
        }
        reader.sources = sources;
    }

    if let Some(xf) = &legacy.x_feed {
        let topics: Vec<String> = xf
            .topics
            .iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        if !topics.is_empty() {
            reader.interests = topics.clone();
        }

        if let Some(xkey) = xf
            .xai_api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            bots.insert(
                "grok".into(),
                BotConfig {
                    kind: BotKind::Xai,
                    command: Vec::new(),
                    base_url: None,
                    model: Some(xf.model.clone()),
                    api_key: Some(xkey.to_string()),
                    search: vec![SearchTool::X, SearchTool::Web],
                    timeout: default_bot_timeout(),
                },
            );
            reader.search = Some("grok".into());

            let handles: Vec<String> = xf
                .accounts
                .iter()
                .map(|a| a.trim().trim_start_matches('@'))
                .filter(|a| !a.is_empty())
                .map(|a| format!("@{a}"))
                .collect();
            if xf.enabled && (!topics.is_empty() || !handles.is_empty()) {
                let mut query_parts = topics;
                if !handles.is_empty() {
                    query_parts.push(format!("accounts: {}", handles.join(", ")));
                }
                let search_every =
                    (xf.refresh_minutes > 0).then(|| format!("{}m", xf.refresh_minutes));
                reader.sources.push(ReaderSourceConfig {
                    kind: ReaderSourceKind::Search,
                    name: Some("X Search".into()),
                    every: search_every,
                    limit: Some(6),
                    enabled: true,
                    url: None,
                    categories: Vec::new(),
                    query: Some(query_parts.join("; ")),
                    mode: None,
                });
            }
        }
    }

    // Legacy `[inbox_watch]` is intentionally dropped during migration.

    let migrated = AppConfig {
        auth_token: legacy.auth_token,
        backups_enabled: legacy.backups_enabled,
        backup_vault_dir: legacy.backup_vault_dir,
        backup_retention_days: legacy.backup_retention_days,
        reply: reply_role,
        sketch: sketch_role,
        reply_max_words,
        bots,
        reader,
        extensions: legacy.extensions,
    };

    let body = toml::to_string_pretty(&migrated)?;
    let full_toml = format!("{CONFIG_HEADER}{body}");
    write_config_0600(config_path, &full_toml)?;
    Ok(Some(full_toml))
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
pub(crate) fn tighten_permissions_0600(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::metadata(path).with_context(|| format!("failed to stat {}", path.display()))?;
    if meta.permissions().mode() & 0o777 != 0o600 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to set 0600 permissions on {}", path.display()))?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn tighten_permissions_0600(_path: &Path) -> Result<()> {
    Ok(())
}

pub(crate) fn write_config_0600(path: &Path, contents: &str) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent)?;
    }
    let fname = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_else(|| "config.toml".into());
    let nonce = &Uuid::new_v4().to_string()[..8];
    let tmp_path = parent.join(format!(".tmp.{fname}.{nonce}"));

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
        // Best-effort removal of unrenamed temp file after a write failure.
        let _ = fs::remove_file(&tmp_path);
    }
    res
}

impl AppConfig {
    pub fn bot<'a>(&'a self, name: &str) -> Result<&'a BotConfig> {
        let key = name.trim();
        if key.is_empty() {
            bail!("bot name is empty");
        }
        self.bots
            .get(key)
            .with_context(|| format!("bot `{key}` is not configured under [bots]"))
    }

    /// Re-reads `config.toml` at the start of every reader run so config edits apply immediately
    /// without restarting the daemon. Runs `migrate_legacy` if legacy sections exist, or returns
    /// `AppConfig::default()` if `config.toml` does not exist yet.
    pub fn reload(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join("config.toml");
        if !path.exists() {
            return Ok(Self::default());
        }
        tighten_permissions_0600(&path)?;
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let effective_raw = match migrate_legacy(&path, &raw)? {
            Some(migrated_toml) => migrated_toml,
            None => raw,
        };
        let mut cfg: Self = toml::from_str(&effective_raw)
            .with_context(|| format!("failed to parse {}", path.display()))?;
        if cfg
            .reader
            .search
            .as_deref()
            .is_some_and(|s| s.trim().is_empty())
        {
            cfg.reader.search = None;
        }
        if cfg
            .reader
            .x_client_id
            .as_deref()
            .is_some_and(|s| s.trim().is_empty())
        {
            cfg.reader.x_client_id = None;
        }
        Ok(cfg)
    }

    pub fn load_or_create(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join("config.toml");
        if !path.exists() {
            fs::create_dir_all(data_dir)?;
            let default_cfg = Self {
                auth_token: Some(generate_secret_hex()),
                ..Self::default()
            };
            let body = toml::to_string_pretty(&default_cfg)?;
            write_config_0600(&path, &format!("{CONFIG_HEADER}{body}"))?;
            return Ok(default_cfg);
        }

        let mut cfg = Self::reload(data_dir)?;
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
        let body = toml::to_string_pretty(self)?;
        write_config_0600(&path, &format!("{CONFIG_HEADER}{body}"))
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_0600_default_config_with_claude_cli_bot_and_zero_key_reader() {
        let tmp = std::env::temp_dir().join(format!("kainote_cfg_def_{}", Uuid::new_v4()));

        // Reloading when config.toml does not exist returns AppConfig::default() without writing a file.
        let missing_reload = AppConfig::reload(&tmp).unwrap();
        assert_eq!(missing_reload.reader.writer, "claude");
        assert!(!tmp.join("config.toml").exists());

        let cfg = AppConfig::load_or_create(&tmp).unwrap();
        let tok = cfg
            .auth_token
            .as_deref()
            .expect("auth_token must be generated");
        assert_eq!(tok.len(), 64);
        assert!(tok.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(cfg.reply, "claude");
        assert_eq!(cfg.sketch, "claude");
        assert_eq!(cfg.reply_max_words, 60);
        let claude = cfg.bot("claude").unwrap();
        assert_eq!(claude.kind, BotKind::Cli);
        assert_eq!(
            claude.command,
            vec!["claude", "-p", "--tools", "", "--no-session-persistence"]
        );

        // Verify ReaderConfig defaults
        assert_eq!(cfg.reader.writer, "claude");
        assert_eq!(cfg.reader.search, None);
        assert_eq!(cfg.reader.search_bot_name(), None);
        assert_eq!(cfg.reader.every, "6h");
        assert_eq!(cfg.reader.quiet_hours, "23:00-06:30");
        assert_eq!(cfg.reader.max_articles_per_run, 6);
        assert_eq!(cfg.reader.rewrite_over_pages, 5);
        assert_eq!(cfg.reader.condense_to_pages, 4);
        assert_eq!(cfg.reader.interests.len(), 3);
        assert_eq!(cfg.reader.avoid, vec!["crypto prices", "engagement bait"]);
        assert_eq!(cfg.reader.prompts_dir, "");
        assert_eq!(cfg.reader.sources.len(), 7);
        assert_eq!(
            cfg.reader
                .sources
                .iter()
                .filter(|s| s.kind == ReaderSourceKind::Rss)
                .count(),
            6
        );
        let arxiv_src = cfg
            .reader
            .sources
            .iter()
            .find(|s| s.kind == ReaderSourceKind::Arxiv)
            .expect("default reader must include arXiv source");
        assert_eq!(
            arxiv_src.categories,
            vec!["cs.DB", "cs.AI", "cs.SE", "cs.DC"]
        );

        // Blank/whitespace search string is treated as None via search_bot_name()
        let mut r_blank = cfg.reader.clone();
        r_blank.search = Some("   ".into());
        assert_eq!(r_blank.search_bot_name(), None);
        r_blank.search = Some(" grok ".into());
        assert_eq!(r_blank.search_bot_name(), Some("grok"));

        let cfg_path = tmp.join("config.toml");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Reloading picks up live file edits without a daemon restart, and migrate_legacy returns None
        let raw = fs::read_to_string(&cfg_path).unwrap();
        assert!(!raw.contains("[x_feed]"));
        assert!(!raw.contains("[papers_and_blogs]"));
        assert!(!raw.contains("[inbox_watch]"));
        assert!(migrate_legacy(&cfg_path, &raw).unwrap().is_none());
        assert!(!tmp.join("config.toml.bak").exists());

        let edited = raw.replace(
            "max_articles_per_run = 6",
            "x_client_id = \"env:X_CLIENT_ID\"\nmax_articles_per_run = 9",
        );
        fs::write(&cfg_path, edited).unwrap();
        let reloaded = AppConfig::reload(&tmp).unwrap();
        assert_eq!(reloaded.reader.max_articles_per_run, 9);
        assert_eq!(
            reloaded.reader.x_client_id.as_deref(),
            Some("env:X_CLIENT_ID")
        );

        // Best-effort cleanup of temporary test directory.
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn migrates_legacy_config_variants_to_bots_and_reader_and_preserves_0600_backup() {
        let tmp = std::env::temp_dir().join(format!("kainote_cfg_mig_{}", Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let cfg_path = tmp.join("config.toml");
        let bak_path = tmp.join("config.toml.bak");

        // 1. Full realistic redacted legacy config: `[reply]` + `[x_feed]` + `[papers_and_blogs]` + `[inbox_watch]`
        let legacy_full = r#"
auth_token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
backups_enabled = true
backup_retention_days = 14

[reply]
provider = "claude-cli"
cli_model = "sonnet"
max_words = 48

[x_feed]
enabled = true
xai_api_key = "env:XAI_API_KEY"
model = "grok-4"
refresh_minutes = 240
topics = ["Database internals", "AI agents"]
accounts = ["@andy_pavlo", "karpathy"]

[papers_and_blogs]
enabled = true
refresh_minutes = 360
arxiv_categories = ["cs.DB", "cs.DC"]
arxiv_max_results = 5
max_items_per_feed = 3

[[papers_and_blogs.rss_feeds]]
name = "Marc Brooker"
url = "https://brooker.co.za/blog/rss.xml"

[[papers_and_blogs.rss_feeds]]
name = "Martin Kleppmann"
url = "https://martin.kleppmann.com/feed.xml"

[inbox_watch]
enabled = true
dir = "/tmp/legacy_kainote_inbox"
"#;
        fs::write(&cfg_path, legacy_full).unwrap();
        let migrated_1 = AppConfig::load_or_create(&tmp).unwrap();
        assert_eq!(migrated_1.reply, "claude");
        assert_eq!(migrated_1.sketch, "claude");
        assert_eq!(migrated_1.reply_max_words, 48);
        assert_eq!(migrated_1.backup_retention_days, 14);
        assert_eq!(
            migrated_1.bot("claude").unwrap().command,
            vec![
                "claude",
                "-p",
                "--tools",
                "",
                "--no-session-persistence",
                "--model",
                "sonnet"
            ]
        );
        let grok = migrated_1.bot("grok").unwrap();
        assert_eq!(grok.kind, BotKind::Xai);
        assert_eq!(grok.model.as_deref(), Some("grok-4"));
        assert_eq!(grok.api_key.as_deref(), Some("env:XAI_API_KEY"));
        assert_eq!(grok.search, vec![SearchTool::X, SearchTool::Web]);

        // Verify [reader] migration from [x_feed] + [papers_and_blogs]
        assert_eq!(migrated_1.reader.writer, "claude");
        assert_eq!(migrated_1.reader.search_bot_name(), Some("grok"));
        assert_eq!(
            migrated_1.reader.interests,
            vec!["Database internals", "AI agents"]
        );
        // 2 RSS + 1 arXiv + 1 Grok X Search source = 4 sources
        assert_eq!(migrated_1.reader.sources.len(), 4);
        assert_eq!(migrated_1.reader.sources[0].kind, ReaderSourceKind::Rss);
        assert_eq!(
            migrated_1.reader.sources[0].name.as_deref(),
            Some("Marc Brooker")
        );
        assert_eq!(migrated_1.reader.sources[0].limit, Some(3));
        assert_eq!(migrated_1.reader.sources[0].every.as_deref(), Some("360m"));
        assert!(migrated_1.reader.sources[0].enabled);

        assert_eq!(migrated_1.reader.sources[2].kind, ReaderSourceKind::Arxiv);
        assert_eq!(
            migrated_1.reader.sources[2].categories,
            vec!["cs.DB", "cs.DC"]
        );
        assert_eq!(migrated_1.reader.sources[2].limit, Some(5));

        assert_eq!(migrated_1.reader.sources[3].kind, ReaderSourceKind::Search);
        assert_eq!(migrated_1.reader.sources[3].every.as_deref(), Some("240m"));
        assert!(migrated_1.reader.sources[3]
            .query
            .as_deref()
            .is_some_and(|q| q.contains("@andy_pavlo") && q.contains("@karpathy")));

        // Verify rewritten TOML has zero legacy sections and .bak is preserved at 0600
        let rewritten_toml = fs::read_to_string(&cfg_path).unwrap();
        assert!(!rewritten_toml.contains("[reply]"));
        assert!(!rewritten_toml.contains("[x_feed]"));
        assert!(!rewritten_toml.contains("[papers_and_blogs]"));
        assert!(!rewritten_toml.contains("[inbox_watch]"));
        assert!(!rewritten_toml.contains("legacy_kainote_inbox"));
        assert!(rewritten_toml.contains("[reader]"));
        assert_eq!(fs::read_to_string(&bak_path).unwrap(), legacy_full);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bak_mode = fs::metadata(&bak_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(bak_mode, 0o600);
            let cfg_mode = fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(cfg_mode, 0o600);
        }

        // 2. Phase-1 intermediate config (`reply = "claude"` string, plus legacy `[papers_and_blogs]` / `[inbox_watch]`)
        let phase1_cfg = r#"
reply = "claude"
sketch = "claude"
reply_max_words = 55

[bots.claude]
kind = "cli"
command = ["claude", "-p"]

[papers_and_blogs]
enabled = false
refresh_minutes = 120
arxiv_categories = ["cs.SE"]
arxiv_max_results = 4
max_items_per_feed = 2

[inbox_watch]
enabled = true
"#;
        let out_p1 = migrate_legacy(&cfg_path, phase1_cfg).unwrap().unwrap();
        let parsed_p1: AppConfig = toml::from_str(&out_p1).unwrap();
        assert_eq!(parsed_p1.reply, "claude");
        assert_eq!(parsed_p1.reply_max_words, 55);
        assert_eq!(parsed_p1.reader.sources.len(), 1);
        assert_eq!(parsed_p1.reader.sources[0].kind, ReaderSourceKind::Arxiv);
        assert!(!parsed_p1.reader.sources[0].enabled);

        // 3. Legacy `gemini` -> OpenAI-compatible endpoint with `env:GEMINI_API_KEY`
        let legacy_gemini = r#"
[reply]
provider = "gemini"
gemini_model = "gemini-2.5-pro"
"#;
        let out_gemini = migrate_legacy(&cfg_path, legacy_gemini).unwrap().unwrap();
        let parsed_gemini: AppConfig = toml::from_str(&out_gemini).unwrap();
        assert_eq!(parsed_gemini.reply, "gemini_api");
        assert_eq!(parsed_gemini.sketch, "gemini_api");
        let gem_bot = parsed_gemini.bot("gemini_api").unwrap();
        assert_eq!(gem_bot.kind, BotKind::Openai);
        assert_eq!(
            gem_bot.base_url.as_deref(),
            Some("https://generativelanguage.googleapis.com/v1beta/openai")
        );
        assert_eq!(gem_bot.model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(gem_bot.api_key.as_deref(), Some("env:GEMINI_API_KEY"));

        // 4. Legacy `agent` -> `reply = ""` queue mode + default `claude` bot for `sketch`
        let legacy_agent = "[reply]\nprovider = \"agent\"\n";
        let out_agent = migrate_legacy(&cfg_path, legacy_agent).unwrap().unwrap();
        let parsed_agent: AppConfig = toml::from_str(&out_agent).unwrap();
        assert_eq!(parsed_agent.reply, "");
        assert_eq!(parsed_agent.sketch, "claude");
        assert!(parsed_agent.bot("claude").is_ok());

        // 5. Legacy `claude`, `codex-cli`, and `command`
        let out_claude_api = migrate_legacy(
            &cfg_path,
            "[reply]\nprovider = \"claude\"\nclaude_model = \"claude-opus-4-6\"\n",
        )
        .unwrap()
        .unwrap();
        let parsed_claude_api: AppConfig = toml::from_str(&out_claude_api).unwrap();
        assert_eq!(parsed_claude_api.reply, "claude_api");
        assert_eq!(
            parsed_claude_api.bot("claude_api").unwrap().kind,
            BotKind::Anthropic
        );

        let out_codex = migrate_legacy(
            &cfg_path,
            "[reply]\nprovider = \"codex-cli\"\ncli_model = \"o3\"\n",
        )
        .unwrap()
        .unwrap();
        let parsed_codex: AppConfig = toml::from_str(&out_codex).unwrap();
        assert_eq!(parsed_codex.reply, "codex");
        assert_eq!(
            parsed_codex.bot("codex").unwrap().command,
            vec![
                "codex",
                "exec",
                "--sandbox",
                "read-only",
                "--skip-git-repo-check",
                "-m",
                "o3"
            ]
        );

        let out_cmd = migrate_legacy(
            &cfg_path,
            "[reply]\nprovider = \"command\"\ncommand = \"my-bot --flag\"\n",
        )
        .unwrap()
        .unwrap();
        let parsed_cmd: AppConfig = toml::from_str(&out_cmd).unwrap();
        assert_eq!(parsed_cmd.reply, "command");
        assert_eq!(
            parsed_cmd.bot("command").unwrap().command,
            vec!["sh", "-c", "my-bot --flag"]
        );

        // Best-effort cleanup of temporary test directory.
        let _ = fs::remove_dir_all(&tmp);
    }
}

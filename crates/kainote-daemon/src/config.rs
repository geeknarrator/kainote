use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use kainote_protocol::auth::hex_encode;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::bots::{default_bot_timeout, BotConfig, BotKind, SearchTool};

const CONFIG_HEADER: &str = "# Kainote Companion Daemon Configuration\n\
# Bots are defined once under [bots.<name>]; roles (`reply`, `sketch`) refer to a bot by name.\n\
# Set `reply = \"\"` to queue margin questions without calling any bot.\n\n";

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
    pub x_feed: XFeedConfig,
    pub papers_and_blogs: PapersAndBlogsConfig,
    pub inbox_watch: InboxWatchConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct XFeedConfig {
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
    pub dir: Option<PathBuf>,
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
            reply: default_reply_bot(),
            sketch: default_sketch_bot(),
            reply_max_words: default_reply_max_words(),
            bots: default_bots(),
            x_feed: XFeedConfig::default(),
            papers_and_blogs: PapersAndBlogsConfig::default(),
            inbox_watch: InboxWatchConfig::default(),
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
#[serde(default)]
struct LegacyAppConfig {
    auth_token: Option<String>,
    #[serde(default = "default_backups_enabled")]
    backups_enabled: bool,
    #[serde(default = "default_backup_vault_dir")]
    backup_vault_dir: String,
    #[serde(default = "default_backup_retention_days")]
    backup_retention_days: u64,
    reply: LegacyReplyConfig,
    bots: BTreeMap<String, BotConfig>,
    x_feed: XFeedConfig,
    papers_and_blogs: PapersAndBlogsConfig,
    inbox_watch: InboxWatchConfig,
}

impl Default for LegacyAppConfig {
    fn default() -> Self {
        Self {
            auth_token: None,
            backups_enabled: default_backups_enabled(),
            backup_vault_dir: default_backup_vault_dir(),
            backup_retention_days: default_backup_retention_days(),
            reply: LegacyReplyConfig::default(),
            bots: BTreeMap::new(),
            x_feed: XFeedConfig::default(),
            papers_and_blogs: PapersAndBlogsConfig::default(),
            inbox_watch: InboxWatchConfig::default(),
        }
    }
}

pub fn migrate_legacy(config_path: &Path, raw: &str) -> Result<Option<String>> {
    let val: toml::Value = toml::from_str(raw)
        .with_context(|| format!("failed to parse TOML in {}", config_path.display()))?;
    if !val.get("reply").is_some_and(|v| v.is_table()) {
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

    let cli_model = legacy
        .reply
        .cli_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cmd_str = legacy
        .reply
        .command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let claude_key = legacy
        .reply
        .claude_api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let gemini_key = legacy
        .reply
        .gemini_api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let raw_pref = legacy.reply.provider.trim().to_ascii_lowercase();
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

    let mut bots = legacy.bots;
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
                    model: Some(legacy.reply.claude_model),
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
                    model: Some(legacy.reply.gemini_model),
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

    if let Some(xkey) = legacy
        .x_feed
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
                model: Some(legacy.x_feed.model.clone()),
                api_key: Some(xkey.to_string()),
                search: vec![SearchTool::X, SearchTool::Web],
                timeout: default_bot_timeout(),
            },
        );
    }

    let migrated = AppConfig {
        auth_token: legacy.auth_token,
        backups_enabled: legacy.backups_enabled,
        backup_vault_dir: legacy.backup_vault_dir,
        backup_retention_days: legacy.backup_retention_days,
        reply: reply_role,
        sketch: sketch_role,
        reply_max_words: legacy.reply.max_words,
        bots,
        x_feed: legacy.x_feed,
        papers_and_blogs: legacy.papers_and_blogs,
        inbox_watch: legacy.inbox_watch,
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

        tighten_permissions_0600(&path)?;
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let effective_raw = match migrate_legacy(&path, &raw)? {
            Some(migrated_toml) => migrated_toml,
            None => raw,
        };
        let mut cfg: Self = toml::from_str(&effective_raw)
            .with_context(|| format!("failed to parse {}", path.display()))?;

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
    fn generates_0600_default_config_with_claude_cli_bot() {
        let tmp = std::env::temp_dir().join(format!("kainote_cfg_def_{}", Uuid::new_v4()));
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

        let cfg_path = tmp.join("config.toml");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Reloading an already-migrated config returns None from migrate_legacy
        let raw = fs::read_to_string(&cfg_path).unwrap();
        assert!(migrate_legacy(&cfg_path, &raw).unwrap().is_none());
        assert!(!tmp.join("config.toml.bak").exists());

        // Best-effort cleanup of temporary test directory.
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn migrates_legacy_config_variants_and_preserves_0600_backup() {
        let tmp = std::env::temp_dir().join(format!("kainote_cfg_mig_{}", Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let cfg_path = tmp.join("config.toml");
        let bak_path = tmp.join("config.toml.bak");

        // 1. Realistic redacted `claude-cli` + `x_feed.xai_api_key` shape
        let legacy_claude_cli = r#"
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
topics = ["Database internals"]
accounts = []
"#;
        fs::write(&cfg_path, legacy_claude_cli).unwrap();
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
        assert_eq!(fs::read_to_string(&bak_path).unwrap(), legacy_claude_cli);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bak_mode = fs::metadata(&bak_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(bak_mode, 0o600);
            let cfg_mode = fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(cfg_mode, 0o600);
        }

        // 2. Legacy `gemini` -> OpenAI-compatible endpoint with `env:GEMINI_API_KEY`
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

        // 3. Legacy `agent` -> `reply = ""` queue mode + default `claude` bot for `sketch`
        let legacy_agent = "[reply]\nprovider = \"agent\"\n";
        let out_agent = migrate_legacy(&cfg_path, legacy_agent).unwrap().unwrap();
        let parsed_agent: AppConfig = toml::from_str(&out_agent).unwrap();
        assert_eq!(parsed_agent.reply, "");
        assert_eq!(parsed_agent.sketch, "claude");
        assert!(parsed_agent.bot("claude").is_ok());

        // 4. Legacy `claude`, `codex-cli`, and `command`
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

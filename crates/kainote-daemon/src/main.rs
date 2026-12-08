mod ai;
mod backup;
mod bots;
mod config;
mod exporter;
mod extensions;
mod ink;
mod learnings;
mod net;
mod overlay_ask;
mod paginator;
mod proc;
mod reader;
mod search;
mod server;
mod service;
mod sketch_ai;
mod store;

use std::io::Read;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use kainote_protocol::{AgentReplyRequest, DocCategory, DocKind, PushDocRequest, DEFAULT_PORT};

use crate::config::AppConfig;
use crate::reader::extract::fetch_url_as_markdown;
use crate::reader::{format_reader_status, run_reader_pipeline, ReaderRunOptions};
use crate::service::{install_service, uninstall_service};
use crate::store::Store;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CategoryArg {
    Plan,
    Reading,
    Sketch,
    Notes,
}

impl From<CategoryArg> for DocCategory {
    fn from(c: CategoryArg) -> Self {
        match c {
            CategoryArg::Plan => DocCategory::Plan,
            CategoryArg::Reading => DocCategory::Reading,
            CategoryArg::Sketch => DocCategory::Sketch,
            CategoryArg::Notes => DocCategory::Notes,
        }
    }
}

#[derive(Parser)]
#[command(
    name = "kainote-daemon",
    about = "Companion daemon & agent CLI for Kainote (reMarkable 1 reader, plans & inline AI replies)"
)]
struct Cli {
    /// Directory where documents, config.toml, reader/, and exported notes live (default: ~/.kainote)
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum ReaderCommand {
    /// Run the reader pipeline once (collect, dedupe, triage, expand, keep-or-condense, verify, push)
    Run {
        /// Run only the matching source name or type (rss, arxiv, search, x_bookmarks, x_timeline)
        #[arg(long)]
        source: Option<String>,
        /// Override per-source candidate limit
        #[arg(long)]
        limit: Option<usize>,
        /// Print candidates, triage verdicts, and the first rendered article to stdout without pushing
        #[arg(long)]
        dry_run: bool,
    },
    /// Show configured sources, last runs, next due times, and recent outcomes
    Status,
}

#[derive(Subcommand)]
enum XCommand {
    /// Authenticate with X via OAuth 2.0 PKCE and enable x_bookmarks / x_timeline sources
    Login,
    /// Remove stored X OAuth tokens (x_token.json)
    Logout,
}

#[derive(Subcommand)]
enum Command {
    /// Start the HTTP companion daemon and background reader scheduler
    Serve {
        /// Address to listen on (0.0.0.0:8787 allows Wi-Fi & USB Ethernet connections from rM1)
        #[arg(long, default_value_t = format!("0.0.0.0:{DEFAULT_PORT}"))]
        bind: String,
        /// Optional bearer token (or set KAINOTE_TOKEN)
        #[arg(long)]
        token: Option<String>,
        /// Seed sample Plan, Reading items, and Sketchpad if the inbox is empty
        #[arg(long)]
        seed_demo: bool,
    },
    /// Push a local file, stdin ('-'), web article/arXiv URL, or blank sketchpad to the reMarkable
    Push {
        /// File path, URL (https://...), or '-' to read from stdin (omit when using --sketch)
        source: Option<String>,
        /// Title displayed in the reMarkable inbox
        #[arg(long)]
        title: Option<String>,
        /// Inbox category tab (plan, reading, sketch, notes)
        #[arg(long, value_enum)]
        category: Option<CategoryArg>,
        /// Force plain text rendering
        #[arg(long)]
        text: bool,
        /// Create a blank dot-grid sketchpad page
        #[arg(long)]
        sketch: bool,
        /// Optional author label
        #[arg(long)]
        author: Option<String>,
        /// Optional row source badge (e.g. "ARXIV", "BLOG")
        #[arg(long)]
        badge: Option<String>,
    },
    /// Run or inspect the reader pipeline
    Reader {
        #[command(subcommand)]
        cmd: ReaderCommand,
    },
    /// Manage X API OAuth 2.0 PKCE authentication (`login` / `logout`)
    X {
        #[command(subcommand)]
        cmd: XCommand,
    },
    /// List documents in the inbox and their status
    List {
        #[arg(long)]
        json: bool,
    },
    /// Print the exported notes & inline replies (review.md or review.json) for a document
    Pull {
        /// Document ID (8-char prefix)
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Search the full text of one document and list matching pages
    Search {
        /// Document ID (8-char prefix)
        id: String,
        /// Word or phrase to find (case-insensitive)
        query: String,
        #[arg(long)]
        json: bool,
    },
    /// List pending handwritten margin questions waiting for an agent to reply
    Questions {
        #[arg(long)]
        json: bool,
    },
    /// Fetch (or block waiting for) the next handwritten question from the reMarkable
    NextQuestion {
        /// Block until the user writes a new question on the reMarkable
        #[arg(long)]
        wait: bool,
        /// Timeout in seconds when --wait is set (0 = wait indefinitely)
        #[arg(long, default_value_t = 0)]
        timeout: u64,
        #[arg(long)]
        json: bool,
    },
    /// Push an inline margin reply directly onto the reMarkable page below the user's handwriting
    Reply {
        /// Pending question ID from `questions` / `next-question`
        question_id: String,
        /// Concise reply text (pass '-' to read from stdin)
        text: String,
        /// Agent badge shown in the reply card header (e.g. Claude, Gemini, Grok, Agent)
        #[arg(long, default_value = "AGENT")]
        agent: String,
    },
    /// Wait until notes are exported from the reMarkable, then print review.md to stdout
    Wait {
        /// Document ID to watch
        id: String,
        /// Timeout in seconds (0 = wait indefinitely)
        #[arg(long, default_value_t = 0)]
        timeout: u64,
        #[arg(long)]
        json: bool,
    },
    /// Keep kainote-daemon running in the background (macOS LaunchAgent or Linux systemd user service)
    InstallService {
        #[arg(long, default_value_t = format!("0.0.0.0:{DEFAULT_PORT}"))]
        bind: String,
    },
    /// Stop and remove the background service installed by install-service
    UninstallService,
    /// Re-render all existing documents from source.txt using the latest full-width paginator layout
    Rerender,
    /// Run artifact pruning, log rotation, human-readable Vault sync, and rolling .tar.gz snapshot
    Backup,
    /// Push sample documents (Plan, X Feed sample, DB/AI Paper, Sketchpad) for immediate testing
    Demo,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let data_dir = cli.data_dir.unwrap_or_else(Store::default_data_dir);
    let store = Store::open(data_dir.clone())?;
    let mut cfg = AppConfig::load_or_create(&data_dir)?;

    match cli.cmd {
        Command::Serve {
            bind,
            token,
            seed_demo,
        } => {
            if seed_demo && store.list_docs()?.is_empty() {
                let seeded = store.seed_demo_docs()?;
                println!("Seeded {} sample documents into inbox.", seeded.len());
            }
            if cfg.backups_enabled {
                spawn_maintenance_worker(store.clone(), data_dir.clone(), cfg.clone());
            }
            let tok = token.or_else(|| std::env::var("KAINOTE_TOKEN").ok());
            server::run_server(&bind, store, cfg, tok)
        }
        Command::Push {
            source,
            title,
            category,
            text,
            sketch,
            author,
            badge,
        } => {
            let (content, source_path, source_url, default_title, default_cat, kind) = if sketch {
                (
                    String::new(),
                    None,
                    None,
                    title.clone().unwrap_or_else(|| "Sketchpad".into()),
                    DocCategory::Sketch,
                    DocKind::Sketch,
                )
            } else {
                let Some(src) = source else {
                    bail!("provide a file path, URL (https://...), '-' for stdin, or --sketch");
                };
                if src.starts_with("http://") || src.starts_with("https://") {
                    let (fetched_title, md) = fetch_url_as_markdown(&src)?;
                    (
                        md,
                        None,
                        Some(src),
                        fetched_title,
                        DocCategory::Reading,
                        DocKind::Markdown,
                    )
                } else if src == "-" {
                    let mut s = String::new();
                    std::io::stdin().read_to_string(&mut s)?;
                    let kind = if text {
                        DocKind::PlainText
                    } else {
                        DocKind::Markdown
                    };
                    (
                        s,
                        None,
                        None,
                        "Agent Document".into(),
                        DocCategory::Plan,
                        kind,
                    )
                } else {
                    let path = PathBuf::from(&src);
                    let s = std::fs::read_to_string(&path)
                        .with_context(|| format!("failed to read {}", path.display()))?;
                    let fname = path
                        .file_stem()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "Document".into());
                    let kind = if text {
                        DocKind::PlainText
                    } else {
                        DocKind::Markdown
                    };
                    (
                        s,
                        Some(path.display().to_string()),
                        None,
                        fname,
                        DocCategory::Plan,
                        kind,
                    )
                }
            };

            let cat = category.map(DocCategory::from).unwrap_or(default_cat);
            let resp = store.push_doc(PushDocRequest {
                title: title.unwrap_or(default_title),
                category: cat,
                kind,
                content,
                source_path,
                source_url,
                author,
                source: badge,
            })?;
            let row_badge = resp
                .summary
                .source
                .as_deref()
                .unwrap_or_else(|| resp.summary.category.badge());
            println!(
                "Pushed `{}` [{}] ({} page{}) -> id: {}",
                resp.summary.title,
                row_badge,
                resp.page_count,
                if resp.page_count == 1 { "" } else { "s" },
                resp.id
            );
            Ok(())
        }
        Command::Reader { cmd } => match cmd {
            ReaderCommand::Run {
                source,
                limit,
                dry_run,
            } => {
                let opts = ReaderRunOptions {
                    source_filter: source,
                    limit_override: limit,
                    force_all_due: true,
                    dry_run,
                };
                let rep = run_reader_pipeline(&store, &data_dir, &opts)?;
                if let Some(dry_out) = &rep.dry_run_output {
                    print!("{dry_out}");
                } else {
                    for note in &rep.notes {
                        println!("[reader] {note}");
                    }
                    for o in &rep.outcomes {
                        println!(
                            "[reader] {} [{}] -> {} ({} pages, {})",
                            o.title, o.source, o.path, o.pages, o.reason
                        );
                    }
                    println!(
                        "Reader run complete: {} article(s) pushed ({} unseen candidates across {} source(s)).",
                        rep.pushed_docs.len(),
                        rep.candidates_unseen,
                        rep.sources_checked
                    );
                }
                Ok(())
            }
            ReaderCommand::Status => {
                print!("{}", format_reader_status(&data_dir)?);
                Ok(())
            }
        },
        Command::X { cmd } => match cmd {
            XCommand::Login => {
                let tok = crate::reader::x::x_login(&data_dir, &mut cfg)?;
                println!("Logged in to X as @{} (id: {}).", tok.username, tok.user_id);
                Ok(())
            }
            XCommand::Logout => {
                if crate::reader::x::x_logout(&data_dir)? {
                    println!("Removed X OAuth token.");
                } else {
                    println!("No X OAuth token found.");
                }
                Ok(())
            }
        },
        Command::List { json } => {
            let docs = store.list_docs()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&docs)?);
            } else if docs.is_empty() {
                println!(
                    "Inbox is empty. Run `kainote-daemon demo`, `kainote-daemon reader run`, or `kainote-daemon push <file-or-url>`."
                );
            } else {
                println!(
                    "{:<10} {:<12} {:<8} {:<5} {:<7} TITLE",
                    "ID", "BADGE", "STATUS", "PGS", "REPLIES"
                );
                for d in docs {
                    let badge = d.source.as_deref().unwrap_or_else(|| d.category.badge());
                    println!(
                        "{:<10} {:<12} {:<8} {:<5} {:<7} {}",
                        d.id,
                        badge,
                        d.status.label(),
                        d.page_count,
                        d.reply_count,
                        d.title
                    );
                }
            }
            Ok(())
        }
        Command::Pull { id, json } => {
            if json {
                let exp = store
                    .load_review_export(&id)?
                    .with_context(|| format!("no exported notes yet for `{id}`"))?;
                println!("{}", serde_json::to_string_pretty(&exp)?);
            } else {
                println!("{}", store.load_review_markdown(&id)?);
            }
            Ok(())
        }
        Command::Search { id, query, json } => {
            let resp = store.search_doc(&id, &query)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!("{} match(es) for \"{}\"", resp.total, resp.query);
                for h in &resp.hits {
                    println!("p{:<4} {} | {}", h.page + 1, h.section, h.snippet);
                }
            }
            Ok(())
        }
        Command::Questions { json } => {
            let qs = store.list_pending_questions()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&qs)?);
            } else if qs.is_empty() {
                println!("No pending handwritten questions.");
            } else {
                println!(
                    "{:<10} {:<10} {:<4} {:<30} CROP_PNG",
                    "QID", "DOC_ID", "PG", "TITLE"
                );
                for q in qs {
                    println!(
                        "{:<10} {:<10} {:<4} {:<30} {}",
                        q.id,
                        q.doc_id,
                        q.page + 1,
                        q.doc_title.chars().take(28).collect::<String>(),
                        q.crop_image_path
                    );
                }
            }
            Ok(())
        }
        Command::NextQuestion {
            wait,
            timeout,
            json,
        } => {
            let start = Instant::now();
            loop {
                let qs = store.list_pending_questions()?;
                if let Some(q) = qs.into_iter().next() {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&q)?);
                    } else {
                        println!("question_id: {}", q.id);
                        println!("doc_id:      {}", q.doc_id);
                        println!("doc_title:   {}", q.doc_title);
                        println!("page:        {}", q.page + 1);
                        println!("crop_image:  {}", q.crop_image_path);
                        if let Some(ctx) = &q.anchor_text {
                            println!("context:     {ctx}");
                        }
                    }
                    return Ok(());
                }
                if !wait {
                    bail!("no pending questions right now (pass --wait to block for the next handwritten note)");
                }
                if timeout > 0 && start.elapsed() >= Duration::from_secs(timeout) {
                    bail!("timed out waiting for next handwritten question");
                }
                thread::sleep(Duration::from_millis(400));
            }
        }
        Command::Reply {
            question_id,
            text,
            agent,
        } => {
            let reply_text = if text == "-" {
                let mut s = String::new();
                std::io::stdin().read_to_string(&mut s)?;
                s
            } else {
                text
            };
            let reply = store.answer_question(
                &question_id,
                AgentReplyRequest {
                    reply_text,
                    agent: Some(agent),
                    handwriting_summary: None,
                },
            )?;
            println!(
                "Posted inline reply [{}] onto page {} (qid={})",
                reply.provider,
                reply.page + 1,
                reply.id
            );
            Ok(())
        }
        Command::Wait { id, timeout, json } => {
            store.load_manifest(&id)?;
            eprintln!("Waiting for notes export on `{id}`...");
            let start = Instant::now();
            loop {
                if let Some(exp) = store.load_review_export(&id)? {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&exp)?);
                    } else {
                        println!("{}", store.load_review_markdown(&id)?);
                    }
                    return Ok(());
                }
                if timeout > 0 && start.elapsed() >= Duration::from_secs(timeout) {
                    bail!("timed out waiting for notes on `{id}`");
                }
                thread::sleep(Duration::from_millis(500));
            }
        }
        Command::InstallService { bind } => install_service(&bind, &data_dir),
        Command::UninstallService => uninstall_service(),
        Command::Rerender => {
            let (docs, pages) = store.rerender_all_docs()?;
            println!("Re-rendered {docs} documents ({pages} full-width pages).");
            Ok(())
        }
        Command::Backup => {
            let pruned = store.prune_transient_artifacts(cfg.backup_retention_days)?;
            println!(
                "[backup] pruned {pruned} expired transient artifact(s) (retention: {}d)",
                cfg.backup_retention_days
            );
            let rotated = backup::rotate_logs(&data_dir, backup::DEFAULT_LOG_MAX_BYTES)?;
            println!("[backup] rotated {rotated} oversized log file(s)");
            let vault_dir = cfg.resolved_vault_dir();
            let synced = backup::sync_vault(&store, &vault_dir)?;
            println!(
                "[backup] synced {synced} document(s)/sketchpad(s) -> {}",
                vault_dir.display()
            );
            let snapshot = backup::create_rolling_snapshot(&data_dir, cfg.backup_retention_days)?;
            println!(
                "[backup] created rolling snapshot -> {}",
                snapshot.display()
            );
            Ok(())
        }
        Command::Demo => {
            let seeded = store.seed_demo_docs()?;
            for r in seeded {
                println!(
                    "Pushed `{}` [{}] ({} pages) -> id: {}",
                    r.summary.title,
                    r.summary.category.badge(),
                    r.page_count,
                    r.id
                );
            }
            Ok(())
        }
    }
}

fn spawn_maintenance_worker(store: Store, data_dir: PathBuf, initial_cfg: AppConfig) {
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(15));
        let six_hours = Duration::from_secs(6 * 3600);
        let twenty_hours = Duration::from_secs(20 * 3600);

        loop {
            let cfg = AppConfig::load_or_create(&data_dir).unwrap_or_else(|_| initial_cfg.clone());
            if cfg.backups_enabled {
                if let Err(e) = store.prune_transient_artifacts(cfg.backup_retention_days) {
                    eprintln!("[maintenance] prune error: {e:#}");
                }
                if let Err(e) = backup::rotate_logs(&data_dir, backup::DEFAULT_LOG_MAX_BYTES) {
                    eprintln!("[maintenance] log rotate error: {e:#}");
                }
                let vault_dir = cfg.resolved_vault_dir();
                if let Err(e) = backup::sync_vault(&store, &vault_dir) {
                    eprintln!("[maintenance] vault sync error: {e:#}");
                }
                let needs_snapshot = backup::newest_snapshot_age(&data_dir)
                    .map(|age| age > twenty_hours)
                    .unwrap_or(true);
                if needs_snapshot {
                    match backup::create_rolling_snapshot(&data_dir, cfg.backup_retention_days) {
                        Ok(path) => println!("[maintenance] created snapshot {}", path.display()),
                        Err(e) => eprintln!("[maintenance] snapshot error: {e:#}"),
                    }
                }
            }
            thread::sleep(six_hours);
        }
    });
}

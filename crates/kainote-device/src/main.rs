mod app;
mod client;
mod hotkey;
mod journal;
mod launcher;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::Parser;
use kainote_protocol::DEFAULT_PORT;

use crate::app::App;
use crate::client::DaemonClient;

#[derive(Parser)]
#[command(
    name = "kainote-device",
    about = "Fast Rust e-ink review & annotation UI for reMarkable 1 (and Mac simulator)"
)]
struct Cli {
    /// Companion daemon base URL (e.g. http://127.0.0.1:8787 on Mac or http://10.11.99.2:8787 on rM1 USB)
    #[arg(long)]
    server: Option<String>,

    /// Optional bearer token (or set KAINOTE_TOKEN)
    #[arg(long)]
    token: Option<String>,

    /// Mac simulator window scale divisor (2 = 702x936, 1 = native 1404x1872)
    #[arg(long, default_value_t = 2)]
    scale: usize,

    /// Run using the native reMarkable 1 /dev/fb0 + evdev driver (Linux only)
    #[arg(long)]
    rm1: bool,

    /// Show the Swiss Hardware boot OS selector (exits 10 for Kainote, 20 for stock reMarkable OS)
    #[arg(long)]
    launcher: bool,

    /// Run background hardware chord listener (Left+Right buttons toggle Kainote <-> reMarkable OS)
    #[arg(long)]
    hotkey_daemon: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.hotkey_daemon {
        return hotkey::run_hotkey_daemon();
    }

    if cli.launcher {
        let choice = if cli.rm1 {
            #[cfg(target_os = "linux")]
            {
                let mut backend = kainote_hal::rm1::Rm1Backend::open()?;
                launcher::run_boot_launcher(&mut backend)?
            }
            #[cfg(not(target_os = "linux"))]
            {
                anyhow::bail!("--rm1 is only supported on Linux (reMarkable 1 hardware)");
            }
        } else {
            #[cfg(feature = "sim")]
            {
                let mut backend = kainote_hal::sim::SimBackend::new(
                    "Kainote — Boot Selector Simulator",
                    cli.scale,
                )?;
                launcher::run_boot_launcher(&mut backend)?
            }
            #[cfg(all(not(feature = "sim"), target_os = "linux"))]
            {
                let mut backend = kainote_hal::rm1::Rm1Backend::open()?;
                launcher::run_boot_launcher(&mut backend)?
            }
            #[cfg(all(not(feature = "sim"), not(target_os = "linux")))]
            {
                anyhow::bail!(
                    "build with `--features sim` for the desktop simulator or cross-compile for Linux rM1"
                );
            }
        };
        std::process::exit(choice.exit_code());
    }
    journal::install_signal_handlers();

    let env_map = load_env_map();
    let server = resolve_server(
        cli.server,
        std::env::var("KAINOTE_SERVER").ok(),
        &env_map,
        cfg!(target_os = "linux"),
    );
    let desktop_cfg_token = if cfg!(not(target_os = "linux")) {
        load_desktop_config_token()
    } else {
        None
    };
    let token = resolve_token(
        cli.token,
        std::env::var("KAINOTE_TOKEN").ok(),
        &env_map,
        desktop_cfg_token,
    );

    let client = DaemonClient::new(&server, token);
    let mut app = App::new(client);

    if cli.rm1 {
        #[cfg(target_os = "linux")]
        {
            let mut backend = kainote_hal::rm1::Rm1Backend::open()?;
            return app.run(&mut backend);
        }
        #[cfg(not(target_os = "linux"))]
        {
            anyhow::bail!("--rm1 is only supported on Linux (reMarkable 1 hardware)");
        }
    }

    #[cfg(feature = "sim")]
    {
        let mut backend =
            kainote_hal::sim::SimBackend::new("Kainote — reMarkable 1 Simulator", cli.scale)?;
        app.run(&mut backend)
    }

    #[cfg(all(not(feature = "sim"), target_os = "linux"))]
    {
        let mut backend = kainote_hal::rm1::Rm1Backend::open()?;
        app.run(&mut backend)
    }

    #[cfg(all(not(feature = "sim"), not(target_os = "linux")))]
    {
        anyhow::bail!(
            "build with `--features sim` for the desktop simulator or cross-compile for Linux rM1"
        );
    }
}

fn non_empty(val: Option<String>) -> Option<String> {
    val.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn load_env_map() -> HashMap<String, String> {
    let etc_path = Path::new("/etc/kainote.env");
    if etc_path.exists() {
        if let Ok(contents) = fs::read_to_string(etc_path) {
            return parse_env_contents(&contents);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            let fallback = PathBuf::from(trimmed).join(".kainote").join("device.env");
            if let Ok(contents) = fs::read_to_string(fallback) {
                return parse_env_contents(&contents);
            }
        }
    }
    HashMap::new()
}

fn parse_env_contents(contents: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = if let Some(rest) = line.strip_prefix("export") {
            if rest.starts_with(char::is_whitespace) {
                rest.trim_start()
            } else {
                line
            }
        } else {
            line
        };
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        if key.is_empty() {
            continue;
        }
        let val = strip_surrounding_quotes(v.trim());
        map.insert(key.to_string(), val.to_string());
    }
    map
}

fn strip_surrounding_quotes(val: &str) -> &str {
    if val.len() >= 2
        && ((val.starts_with('"') && val.ends_with('"'))
            || (val.starts_with('\'') && val.ends_with('\'')))
    {
        &val[1..val.len() - 1]
    } else {
        val
    }
}

fn load_desktop_config_token() -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let trimmed = home.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cfg_path = PathBuf::from(trimmed).join(".kainote").join("config.toml");
    let contents = fs::read_to_string(cfg_path).ok()?;
    parse_toml_auth_token(&contents)
}

fn parse_toml_auth_token(contents: &str) -> Option<String> {
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if k.trim() != "auth_token" {
            continue;
        }
        let v_clean = v.split('#').next().unwrap_or(v).trim();
        let unquoted = strip_surrounding_quotes(v_clean).trim();
        if !unquoted.is_empty() {
            return Some(unquoted.to_string());
        }
    }
    None
}

fn resolve_server(
    cli_server: Option<String>,
    env_server: Option<String>,
    env_map: &HashMap<String, String>,
    is_linux: bool,
) -> String {
    non_empty(cli_server)
        .or_else(|| non_empty(env_server))
        .or_else(|| non_empty(env_map.get("KAINOTE_SERVER").cloned()))
        .unwrap_or_else(|| {
            if is_linux {
                format!("http://10.11.99.2:{DEFAULT_PORT},http://Mac.fritz.box:{DEFAULT_PORT}")
            } else {
                format!("http://127.0.0.1:{DEFAULT_PORT}")
            }
        })
}

fn resolve_token(
    cli_token: Option<String>,
    env_token: Option<String>,
    env_map: &HashMap<String, String>,
    desktop_cfg_token: Option<String>,
) -> Option<String> {
    non_empty(cli_token)
        .or_else(|| non_empty(env_token))
        .or_else(|| non_empty(env_map.get("KAINOTE_TOKEN").cloned()))
        .or_else(|| non_empty(desktop_cfg_token))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_env_handles_comments_export_and_quotes() {
        let raw = r#"
            # Provisioned by kainotectl device install
            export KAINOTE_SERVER="http://10.11.99.2:8787,http://192.168.178.42:8787"
            KAINOTE_TOKEN='kn_secret_123'
            PLAIN_VAL = hello_world
            EMPTY_QUOTED = ""
        "#;
        let map = parse_env_contents(raw);
        assert_eq!(
            map.get("KAINOTE_SERVER").map(String::as_str),
            Some("http://10.11.99.2:8787,http://192.168.178.42:8787")
        );
        assert_eq!(
            map.get("KAINOTE_TOKEN").map(String::as_str),
            Some("kn_secret_123")
        );
        assert_eq!(
            map.get("PLAIN_VAL").map(String::as_str),
            Some("hello_world")
        );
        assert_eq!(map.get("EMPTY_QUOTED").map(String::as_str), Some(""));
    }

    #[test]
    fn server_and_token_priority_order_is_respected() {
        let map =
            parse_env_contents("KAINOTE_SERVER=http://from-file:8787\nKAINOTE_TOKEN=file_tok\n");

        assert_eq!(
            resolve_server(
                Some("http://from-cli:8787".into()),
                Some("http://from-env:8787".into()),
                &map,
                true
            ),
            "http://from-cli:8787"
        );
        assert_eq!(
            resolve_server(
                Some("   ".into()),
                Some("http://from-env:8787".into()),
                &map,
                true
            ),
            "http://from-env:8787"
        );
        assert_eq!(
            resolve_server(None, Some("".into()), &map, true),
            "http://from-file:8787"
        );
        assert_eq!(
            resolve_server(None, None, &HashMap::new(), true),
            "http://10.11.99.2:8787,http://Mac.fritz.box:8787"
        );
        assert_eq!(
            resolve_server(None, None, &HashMap::new(), false),
            "http://127.0.0.1:8787"
        );

        let cfg_tok = parse_toml_auth_token(
            "# Kainote config\nport = 8787\nauth_token = \"kn_local_mac\" # inline comment\n",
        );
        assert_eq!(cfg_tok.as_deref(), Some("kn_local_mac"));
        assert_eq!(
            resolve_token(None, None, &map, cfg_tok.clone()).as_deref(),
            Some("file_tok")
        );
        assert_eq!(
            resolve_token(None, None, &HashMap::new(), cfg_tok).as_deref(),
            Some("kn_local_mac")
        );
    }
}

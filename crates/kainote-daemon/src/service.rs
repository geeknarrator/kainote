use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};

const LABEL: &str = "com.kainote.daemon";

/// Installs a macOS LaunchAgent so `kainote-daemon serve` stays running automatically at login.
pub fn install_launchd_service(bind: &str, data_dir: &Path) -> Result<()> {
    if !cfg!(target_os = "macos") {
        bail!(
            "install-service currently supports macOS launchd; on Linux use a systemd user service"
        );
    }

    let exe = std::env::current_exe().context("could not determine kainote-daemon binary path")?;
    let home = std::env::var("HOME").context("HOME not set")?;
    let agents_dir = PathBuf::from(&home).join("Library/LaunchAgents");
    let logs_dir = PathBuf::from(&home).join("Library/Logs");
    fs::create_dir_all(&agents_dir)?;
    fs::create_dir_all(&logs_dir)?;

    let plist_path = agents_dir.join(format!("{LABEL}.plist"));
    let stdout_log = logs_dir.join("kainote-daemon.log");
    let stderr_log = logs_dir.join("kainote-daemon.err.log");

    // Ensure Homebrew / usr/local / cargo bins are in PATH under launchd so local CLI agents (`claude`, `gemini`, `codex`) work seamlessly.
    let mut env_xml = format!(
        "        <key>PATH</key>\n        <string>{}/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>\n        <key>HOME</key>\n        <string>{}</string>\n",
        xml_escape(&home),
        xml_escape(&home),
    );
    for var in [
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
        "XAI_API_KEY",
        "KAINOTE_TOKEN",
    ] {
        if let Ok(val) = std::env::var(var) {
            if !val.trim().is_empty() {
                env_xml.push_str(&format!(
                    "        <key>{var}</key>\n        <string>{}</string>\n",
                    xml_escape(&val)
                ));
            }
        }
    }

    let env_section = if env_xml.is_empty() {
        String::new()
    } else {
        format!("    <key>EnvironmentVariables</key>\n    <dict>\n{env_xml}    </dict>\n")
    };

    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>--data-dir</string>
        <string>{data_dir}</string>
        <string>serve</string>
        <string>--bind</string>
        <string>{bind}</string>
    </array>
{env_section}    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>{stdout_log}</string>
    <key>StandardErrorPath</key>
    <string>{stderr_log}</string>
</dict>
</plist>
"#,
        exe = xml_escape(&exe.display().to_string()),
        data_dir = xml_escape(&data_dir.display().to_string()),
        bind = xml_escape(bind),
        stdout_log = xml_escape(&stdout_log.display().to_string()),
        stderr_log = xml_escape(&stderr_log.display().to_string()),
    );

    fs::write(&plist_path, plist)
        .with_context(|| format!("failed to write {}", plist_path.display()))?;

    let plist_str = plist_path.display().to_string();
    let unload_spec = crate::proc::ProcSpec {
        program: "launchctl",
        args: &["unload", &plist_str],
        cwd: None,
        clear_env: false,
        env: &[],
    };
    // Service may not be loaded yet on a fresh install; ignore unload result.
    let _ = crate::proc::run(&unload_spec, &[], Duration::from_secs(15), 64 * 1024);

    let load_spec = crate::proc::ProcSpec {
        program: "launchctl",
        args: &["load", "-w", &plist_str],
        cwd: None,
        clear_env: false,
        env: &[],
    };
    let load_out = crate::proc::run(&load_spec, &[], Duration::from_secs(15), 64 * 1024)
        .context("failed to run launchctl load")?;

    if load_out.success {
        println!(
            "Installed & started macOS LaunchAgent: {}",
            plist_path.display()
        );
        println!("Daemon is now running in the background at http://{bind}");
        println!("Logs: {}", stdout_log.display());
    } else {
        println!("Wrote LaunchAgent plist to {}", plist_path.display());
        println!(
            "Run manually to start: launchctl load -w {}",
            plist_path.display()
        );
    }
    Ok(())
}

pub fn uninstall_launchd_service() -> Result<()> {
    let home = std::env::var("HOME").context("HOME not set")?;
    let plist_path = PathBuf::from(&home)
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"));
    if plist_path.exists() {
        let plist_str = plist_path.display().to_string();
        let unload_spec = crate::proc::ProcSpec {
            program: "launchctl",
            args: &["unload", "-w", &plist_str],
            cwd: None,
            clear_env: false,
            env: &[],
        };
        // Service may already be unloaded; remove plist file regardless.
        let _ = crate::proc::run(&unload_spec, &[], Duration::from_secs(15), 64 * 1024);
        fs::remove_file(&plist_path)?;
        println!("Stopped and removed LaunchAgent: {}", plist_path.display());
    } else {
        println!("LaunchAgent is not installed.");
    }
    Ok(())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
